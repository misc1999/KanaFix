//! RDP の文字入力が続く間だけ対象ウィンドウの IME を閉じ、止まったら戻す。

use std::fmt;

use windows::Win32::Foundation::{GetLastError, ERROR_TIMEOUT, HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_IME_CONTROL,
};

use crate::log;

/// WM_IME_CONTROL で IME の開閉状態を尋ねる指示。
const IMC_GETOPENSTATUS: usize = 0x0005;
/// WM_IME_CONTROL で IME の開閉を切り替える指示。
const IMC_SETOPENSTATUS: usize = 0x0006;
/// IME の返事を待つ上限（ミリ秒）。
const IME_REPLY_TIMEOUT_MS: u32 = 200;

/// ウィンドウの IME に指示が届かなかった理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImeControlError {
    /// ウィンドウに IME のウィンドウが無い（ウィンドウが閉じられた場合を含む）。
    NoImeWindow { window: isize },
    /// IME のウィンドウが時間内に返事をしなかった。
    NoReply { window: isize },
    /// IME のウィンドウへ指示を送ること自体を OS が拒んだ。
    SendRejected { window: isize, os_code: u32 },
}

impl fmt::Display for ImeControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoImeWindow { window } => {
                write!(f, "ウィンドウ {window:#x} に IME のウィンドウがありません")
            }
            Self::NoReply { window } => write!(
                f,
                "ウィンドウ {window:#x} の IME が {IME_REPLY_TIMEOUT_MS}ms 以内に応答しませんでした"
            ),
            Self::SendRejected { window, os_code } => write!(
                f,
                "ウィンドウ {window:#x} の IME へ指示を送れませんでした (Win32 エラー {os_code})"
            ),
        }
    }
}

/// ウィンドウの IME の開閉を読み書きする操作。
pub(crate) trait ImeControl {
    /// IME が開いている（かな入力の状態）か。
    fn is_open(&self, window: isize) -> Result<bool, ImeControlError>;
    /// IME を開くか閉じる。
    fn set_open(&self, window: isize, open: bool) -> Result<(), ImeControlError>;
}

/// 実際のウィンドウの IME を WM_IME_CONTROL で操作する。
pub(crate) struct SystemIme;

impl SystemIme {
    /// IME のウィンドウへ WM_IME_CONTROL を送り、返事を受け取る。
    fn control(window: isize, command: usize, value: isize) -> Result<usize, ImeControlError> {
        // SAFETY: ImmGetDefaultIMEWnd はハンドル値を読むだけで、無効なハンドルには
        // 空のハンドルを返す。
        let ime_window = unsafe { ImmGetDefaultIMEWnd(HWND(window as *mut _)) };
        if ime_window.0.is_null() {
            return Err(ImeControlError::NoImeWindow { window });
        }
        let mut reply = 0usize;
        // SAFETY: `reply` は呼び出しの間有効なローカル変数。宛先が応答しなくても
        // 上限時間で戻る。
        let sent = unsafe {
            SendMessageTimeoutW(
                ime_window,
                WM_IME_CONTROL,
                WPARAM(command),
                LPARAM(value),
                SMTO_ABORTIFHUNG,
                IME_REPLY_TIMEOUT_MS,
                Some(&mut reply),
            )
        };
        if sent.0 == 0 {
            // SAFETY: GetLastError は引数を取らず、呼び出しスレッドの値を読むだけ。
            let os_error = unsafe { GetLastError() };
            return Err(Self::send_failure(window, os_error.0));
        }
        Ok(reply)
    }

    /// 送信失敗の Win32 エラーを、時間切れとそれ以外に分ける。
    fn send_failure(window: isize, os_code: u32) -> ImeControlError {
        if os_code == ERROR_TIMEOUT.0 {
            ImeControlError::NoReply { window }
        } else {
            ImeControlError::SendRejected { window, os_code }
        }
    }
}

impl ImeControl for SystemIme {
    fn is_open(&self, window: isize) -> Result<bool, ImeControlError> {
        Self::control(window, IMC_GETOPENSTATUS, 0).map(|reply| reply != 0)
    }

    fn set_open(&self, window: isize, open: bool) -> Result<(), ImeControlError> {
        Self::control(window, IMC_SETOPENSTATUS, isize::from(open)).map(|_| ())
    }
}

/// いま面倒を見ているウィンドウと、その IME をどうしたか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watch {
    /// どのウィンドウも見ていない。
    Idle,
    /// 開いていた IME に閉じる指示を出した。後で開き直す。
    Suspended { window: isize },
    /// IME に手を付けなかった（最初から閉じていた、または状態を読めなかった）。
    LeftAlone { window: isize },
}

/// 文字入力の間だけ IME を閉じ、終わったら元の状態に戻す。
pub(crate) struct ImeSuspender<C: ImeControl> {
    control: C,
    watch: Watch,
}

impl<C: ImeControl> ImeSuspender<C> {
    pub(crate) fn new(control: C) -> Self {
        Self {
            control,
            watch: Watch::Idle,
        }
    }

    /// `window` の IME が開いていれば閉じる。別のウィンドウを閉じていたら先に戻す。
    pub(crate) fn suspend(&mut self, window: isize) {
        if matches!(
            self.watch,
            Watch::Suspended { window: watched } | Watch::LeftAlone { window: watched }
                if watched == window
        ) {
            return;
        }
        self.resume();
        self.watch = match self.control.is_open(window) {
            Ok(true) => {
                if let Err(error) = self.control.set_open(window, false) {
                    log::warn(format_args!("IME を閉じられませんでした: {error}"));
                }
                Watch::Suspended { window }
            }
            Ok(false) => Watch::LeftAlone { window },
            Err(error) => {
                log::warn(format_args!("IME の状態を読めませんでした: {error}"));
                Watch::LeftAlone { window }
            }
        };
    }

    /// 閉じていた IME を開き直し、どのウィンドウも見ていない状態に戻る。
    pub(crate) fn resume(&mut self) {
        if let Watch::Suspended { window } = self.watch {
            if let Err(error) = self.control.set_open(window, true) {
                log::warn(format_args!("IME を開き直せませんでした: {error}"));
            }
        }
        self.watch = Watch::Idle;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// 開閉状態を覚え、受けた指示を記録するテスト用の IME。
    #[derive(Clone, Default)]
    pub(crate) struct FakeIme {
        open: Arc<Mutex<HashMap<isize, bool>>>,
        calls: Arc<Mutex<Vec<(isize, bool)>>>,
        unreachable: Arc<Mutex<Vec<isize>>>,
        late_reply: Arc<Mutex<Vec<isize>>>,
    }

    impl FakeIme {
        pub(crate) fn with_open(windows: &[(isize, bool)]) -> Self {
            let fake = Self::default();
            fake.open.lock().unwrap().extend(windows.iter().copied());
            fake
        }

        pub(crate) fn set_calls(&self) -> Vec<(isize, bool)> {
            self.calls.lock().unwrap().clone()
        }

        /// 指示は効くが、返事が時間内に来ないウィンドウにする。
        fn make_reply_late(&self, window: isize, late: bool) {
            let mut windows = self.late_reply.lock().unwrap();
            windows.retain(|&w| w != window);
            if late {
                windows.push(window);
            }
        }

        fn make_unreachable(&self, window: isize) {
            self.unreachable.lock().unwrap().push(window);
        }

        fn check_reachable(&self, window: isize) -> Result<(), ImeControlError> {
            if self.unreachable.lock().unwrap().contains(&window) {
                return Err(ImeControlError::NoReply { window });
            }
            Ok(())
        }
    }

    impl ImeControl for FakeIme {
        fn is_open(&self, window: isize) -> Result<bool, ImeControlError> {
            self.check_reachable(window)?;
            self.open
                .lock()
                .unwrap()
                .get(&window)
                .copied()
                .ok_or(ImeControlError::NoImeWindow { window })
        }

        fn set_open(&self, window: isize, open: bool) -> Result<(), ImeControlError> {
            self.check_reachable(window)?;
            if !self.open.lock().unwrap().contains_key(&window) {
                return Err(ImeControlError::NoImeWindow { window });
            }
            self.open.lock().unwrap().insert(window, open);
            self.calls.lock().unwrap().push((window, open));
            if self.late_reply.lock().unwrap().contains(&window) {
                return Err(ImeControlError::NoReply { window });
            }
            Ok(())
        }
    }

    #[test]
    fn suspend_closes_open_ime_and_resume_reopens_it() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(1);
        assert_eq!(ime.is_open(1), Ok(false));

        suspender.resume();
        assert_eq!(ime.set_calls(), vec![(1, false), (1, true)]);
    }

    #[test]
    fn already_closed_ime_is_left_closed_after_resume() {
        let ime = FakeIme::with_open(&[(1, false)]);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(1);
        suspender.resume();

        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn repeated_suspend_on_same_window_asks_ime_only_once() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(1);
        suspender.suspend(1);
        suspender.suspend(1);

        assert_eq!(ime.set_calls(), vec![(1, false)]);
    }

    #[test]
    fn moving_to_another_window_reopens_the_previous_one_first() {
        let ime = FakeIme::with_open(&[(1, true), (2, true)]);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(1);
        suspender.suspend(2);

        assert_eq!(ime.set_calls(), vec![(1, false), (1, true), (2, false)]);
    }

    #[test]
    fn resume_without_suspend_does_nothing() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.resume();

        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn window_without_ime_is_left_alone() {
        let ime = FakeIme::default();
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(7);
        suspender.resume();

        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn unresponsive_ime_is_not_reopened_later() {
        let ime = FakeIme::with_open(&[(1, true)]);
        ime.make_unreachable(1);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(1);
        suspender.resume();

        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn ime_closed_by_a_late_reply_is_still_reopened() {
        let ime = FakeIme::with_open(&[(1, true)]);
        ime.make_reply_late(1, true);
        let mut suspender = ImeSuspender::new(ime.clone());

        suspender.suspend(1);
        ime.make_reply_late(1, false);
        suspender.resume();

        assert_eq!(ime.is_open(1), Ok(true));
    }

    #[test]
    fn window_closed_while_suspended_does_not_block_the_next_suspend() {
        let ime = FakeIme::with_open(&[(1, true), (2, true)]);
        let mut suspender = ImeSuspender::new(ime.clone());
        suspender.suspend(1);
        ime.open.lock().unwrap().remove(&1);

        suspender.suspend(2);

        assert_eq!(ime.set_calls(), vec![(1, false), (2, false)]);
    }

    #[test]
    fn error_messages_name_the_window_and_the_reason() {
        let missing = ImeControlError::NoImeWindow { window: 0x1a }.to_string();
        let silent = ImeControlError::NoReply { window: 0x1a }.to_string();

        assert!(missing.contains("0x1a") && missing.contains("IME のウィンドウがありません"));
        assert!(silent.contains("0x1a") && silent.contains("応答しませんでした"));
        let rejected = ImeControlError::SendRejected {
            window: 0x1a,
            os_code: 5,
        }
        .to_string();
        assert!(rejected.contains("0x1a") && rejected.contains("Win32 エラー 5"));
    }

    #[test]
    fn send_failure_separates_a_timeout_from_other_os_errors() {
        assert_eq!(
            SystemIme::send_failure(7, ERROR_TIMEOUT.0),
            ImeControlError::NoReply { window: 7 }
        );
        assert_eq!(
            SystemIme::send_failure(7, 5),
            ImeControlError::SendRejected {
                window: 7,
                os_code: 5
            }
        );
    }
}
