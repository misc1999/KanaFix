//! 横取りしたキーイベントを一定間隔で再注入するワーカーと送信チャネル。

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY,
};

use crate::foreground::target_foreground_window;
use crate::ime::{ImeControl, ImeSuspender, SystemIme};
use crate::keys::{MAGIC, VK_PACKET};
use crate::log;

/// 再注入が途切れてから、閉じていた IME を開き直すまでの時間。
const IME_RESUME_IDLE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InjectEvent {
    pub(crate) vk: u32,
    pub(crate) scan: u32,
    pub(crate) up: bool,
    /// 拡張キー（右 Ctrl や矢印など）として届いたか。
    pub(crate) extended: bool,
}

/// 横取りしたイベントをワーカーへ渡せなかった理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueError {
    /// 再注入ワーカーがまだ起動していない、または止められた。
    WorkerNotRunning,
    /// 再注入ワーカーが異常終了し、受け取る側がいない。
    WorkerGone,
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkerNotRunning => write!(f, "再注入ワーカーが動いていません"),
            Self::WorkerGone => write!(f, "再注入ワーカーが異常終了しています"),
        }
    }
}

/// SendInput が再注入を受け付けなかったこと。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InjectError {
    vk: u32,
    up: bool,
    os_code: u32,
}

impl fmt::Display for InjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let action = if self.up { "解放" } else { "押下" };
        write!(
            f,
            "仮想キー {:#04x} の{action}を SendInput が受け付けませんでした",
            self.vk
        )?;
        if self.os_code == 0 {
            write!(
                f,
                " (Win32 エラーの報告なし。前面のアプリが kanafix より高い権限で動いている場合に起きます)"
            )
        } else {
            write!(f, " (Win32 エラー {})", self.os_code)
        }
    }
}

/// 横取りしたイベントを積む側。
struct Outbox {
    tx: Sender<InjectEvent>,
    pending: Arc<AtomicUsize>,
}

impl Outbox {
    fn push(&self, event: InjectEvent) -> Result<(), QueueError> {
        self.pending.fetch_add(1, Ordering::SeqCst);
        self.tx.send(event).map_err(|_| {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            QueueError::WorkerGone
        })
    }

    fn has_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst) > 0
    }
}

/// 積まれたイベントを取り出す側。
struct Inbox {
    rx: Receiver<InjectEvent>,
    pending: Arc<AtomicUsize>,
}

impl Inbox {
    fn recv_timeout(&self, timeout: Duration) -> Result<InjectEvent, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// 取り出したイベント 1 件の扱いが済んだことを記録する。
    fn mark_done(&self) {
        self.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 積む側と取り出す側の組を作る。
fn event_channel() -> (Outbox, Inbox) {
    let (tx, rx) = mpsc::channel();
    let pending = Arc::new(AtomicUsize::new(0));
    (
        Outbox {
            tx,
            pending: Arc::clone(&pending),
        },
        Inbox { rx, pending },
    )
}

/// フックがイベントを積む先。ワーカーが動いている間だけ中身がある。
static OUTBOX: Mutex<Option<Outbox>> = Mutex::new(None);

/// 再注入の間隔と、入力が途切れたとみなすまでの時間。
#[derive(Clone, Copy)]
struct Pacing {
    pace: Duration,
    idle: Duration,
}

/// 起動した再注入ワーカー。
pub(crate) struct Worker {
    handle: JoinHandle<()>,
}

impl Worker {
    /// チャネルを閉じ、ワーカーが残りを送り終えて IME を戻すのを待つ。
    pub(crate) fn stop(self) {
        *OUTBOX.lock().unwrap_or_else(PoisonError::into_inner) = None;
        if self.handle.join().is_err() {
            log::warn(format_args!(
                "再注入ワーカーが異常終了していたため、IME を戻せなかった可能性があります"
            ));
        }
    }
}

/// 再注入ワーカーを起動し、送信チャネルを登録する。
/// 以降 [`send_event`] で積んだイベントが `pace` 間隔で再注入される。
pub(crate) fn start_worker(pace: Duration) -> Worker {
    let (outbox, inbox) = event_channel();
    *OUTBOX.lock().unwrap_or_else(PoisonError::into_inner) = Some(outbox);

    let pacing = Pacing {
        pace,
        idle: IME_RESUME_IDLE,
    };
    let handle = thread::spawn(move || {
        let mut suspender = ImeSuspender::new(SystemIme);
        reinject_events(
            &inbox,
            pacing,
            &mut suspender,
            target_foreground_window,
            inject,
        );
    });
    Worker { handle }
}

/// 取り出したイベント 1 件の結末。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Delivered,
    /// 前面が対象アプリでなくなっていたので届けなかった。
    Discarded,
    Failed(InjectError),
}

/// 届けられなかった入力の件数と、最後の失敗の原因。
#[derive(Default)]
struct Losses {
    discarded: usize,
    failed: usize,
    last_failure: Option<InjectError>,
}

impl Losses {
    fn record(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Delivered => {}
            Outcome::Discarded => self.discarded += 1,
            Outcome::Failed(error) => {
                self.failed += 1;
                self.last_failure = Some(error);
            }
        }
    }

    /// 記録を空に戻し、通知する文を返す。失われた入力が無ければ空。
    fn take_report(&mut self) -> Vec<String> {
        let losses = std::mem::take(self);
        let mut lines = Vec::new();
        if losses.discarded > 0 {
            lines.push(format!(
                "前面が対象アプリでなくなったため、再注入待ちの入力 {} 件を捨てました",
                losses.discarded
            ));
        }
        if let Some(error) = losses.last_failure {
            lines.push(format!(
                "入力 {} 件を再注入できませんでした。最後の原因: {error}",
                losses.failed
            ));
        }
        lines
    }

    fn report(&mut self) {
        for line in self.take_report() {
            log::warn(format_args!("{line}"));
        }
    }
}

/// イベント 1 件を、いま前面にある対象アプリへ渡す。前面が対象アプリでなければ
/// 押下は捨て、解放だけを渡す。RDP の文字を渡す前にそのウィンドウの IME を閉じる。
fn reinject_one<C: ImeControl>(
    event: &InjectEvent,
    suspender: &mut ImeSuspender<C>,
    target_window: Option<isize>,
    deliver: &mut impl FnMut(&InjectEvent) -> Result<(), InjectError>,
) -> Outcome {
    match target_window {
        Some(window) if event.vk == VK_PACKET => suspender.suspend(window),
        Some(_) => {}
        None if event.up => {}
        None => return Outcome::Discarded,
    }
    match deliver(event) {
        Ok(()) => Outcome::Delivered,
        Err(error) => Outcome::Failed(error),
    }
}

/// チャネルが閉じるまで、届いたイベントを `pace` 間隔で `deliver` に渡す。
/// `idle` の間何も届かなければ、閉じていた IME を開き直し、失われた入力を通知する。
fn reinject_events<C: ImeControl>(
    inbox: &Inbox,
    pacing: Pacing,
    suspender: &mut ImeSuspender<C>,
    foreground: impl Fn() -> Option<isize>,
    mut deliver: impl FnMut(&InjectEvent) -> Result<(), InjectError>,
) {
    let mut losses = Losses::default();
    loop {
        match inbox.recv_timeout(pacing.idle) {
            Ok(event) => {
                losses.record(reinject_one(&event, suspender, foreground(), &mut deliver));
                thread::sleep(pacing.pace);
                inbox.mark_done();
            }
            Err(RecvTimeoutError::Timeout) => {
                suspender.resume();
                losses.report();
            }
            Err(RecvTimeoutError::Disconnected) => {
                suspender.resume();
                losses.report();
                return;
            }
        }
    }
}

/// イベントをワーカーへ積む。
pub(crate) fn send_event(event: InjectEvent) -> Result<(), QueueError> {
    OUTBOX
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .ok_or(QueueError::WorkerNotRunning)?
        .push(event)
}

/// 再注入を待っているイベントが残っているか。
pub(crate) fn has_pending() -> bool {
    OUTBOX
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(Outbox::has_pending)
}

/// 押下か解放かを表すフラグ。
fn key_up_flag(up: bool) -> KEYBD_EVENT_FLAGS {
    if up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    }
}

/// 1 件のキーボードイベントを表す INPUT を組み立てる。
fn build_input(event: &InjectEvent) -> INPUT {
    let ki = if event.vk == VK_PACKET {
        KEYBDINPUT {
            wVk: VIRTUAL_KEY(0),
            wScan: event.scan as u16,
            dwFlags: KEYEVENTF_UNICODE | key_up_flag(event.up),
            time: 0,
            dwExtraInfo: MAGIC,
        }
    } else {
        let extended = if event.extended {
            KEYEVENTF_EXTENDEDKEY
        } else {
            KEYBD_EVENT_FLAGS(0)
        };
        KEYBDINPUT {
            wVk: VIRTUAL_KEY(event.vk as u16),
            wScan: event.scan as u16,
            dwFlags: extended | key_up_flag(event.up),
            time: 0,
            dwExtraInfo: MAGIC,
        }
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

/// イベントを 1 件再注入する。MAGIC を付与してフック側で除外できるようにする。
fn inject(event: &InjectEvent) -> Result<(), InjectError> {
    let input = build_input(event);
    // SAFETY: `input` は 1 件分の有効な INPUT。スライス長と要素サイズは整合し、
    // SendInput はこの値を読むだけで書き換えない。
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        // SAFETY: GetLastError は引数を取らず、呼び出しスレッドの値を読むだけ。
        let os_code = unsafe { GetLastError() }.0;
        return Err(InjectError {
            vk: event.vk,
            up: event.up,
            os_code,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ime::tests::FakeIme;
    use crate::keys::VK_BACK;
    use std::cell::Cell;
    use std::time::Instant;

    const VK_RETURN: u32 = 0x0D;
    const VK_RIGHT: u32 = 0x27;
    const BACKSPACE_SCAN: u32 = 0x0E;
    const NO_PACE: Duration = Duration::ZERO;
    const LONG_IDLE: Duration = Duration::from_secs(60);
    const SHORT_IDLE: Duration = Duration::from_millis(20);
    const REOPEN_DEADLINE: Duration = Duration::from_secs(5);
    const QUICK: Pacing = Pacing {
        pace: NO_PACE,
        idle: LONG_IDLE,
    };

    fn packet(scan: u32) -> InjectEvent {
        InjectEvent {
            vk: VK_PACKET,
            scan,
            up: false,
            extended: false,
        }
    }

    fn backspace() -> InjectEvent {
        InjectEvent {
            vk: VK_BACK,
            scan: BACKSPACE_SCAN,
            up: false,
            extended: false,
        }
    }

    fn released(event: InjectEvent) -> InjectEvent {
        InjectEvent { up: true, ..event }
    }

    fn rejected(event: &InjectEvent) -> InjectError {
        InjectError {
            vk: event.vk,
            up: event.up,
            os_code: 5,
        }
    }

    /// イベントを積んでからチャネルを閉じ、`foreground` が前面の間に渡されたものを返す。
    fn run_with_foreground(
        events: &[InjectEvent],
        ime: &FakeIme,
        foreground: impl Fn() -> Option<isize>,
    ) -> Vec<InjectEvent> {
        let (outbox, inbox) = event_channel();
        for event in events {
            outbox.push(*event).unwrap();
        }
        drop(outbox);
        let mut delivered = Vec::new();
        let mut suspender = ImeSuspender::new(ime.clone());
        reinject_events(&inbox, QUICK, &mut suspender, foreground, |event| {
            delivered.push(*event);
            Ok(())
        });
        delivered
    }

    fn run(events: &[InjectEvent], ime: &FakeIme) -> Vec<InjectEvent> {
        run_with_foreground(events, ime, || Some(1))
    }

    #[test]
    fn events_are_delivered_in_the_order_they_were_queued() {
        let ime = FakeIme::with_open(&[(1, false)]);
        let events = [packet(0x3042), backspace(), packet(0x4EEE)];

        assert_eq!(run(&events, &ime), events);
    }

    #[test]
    fn rdp_character_closes_open_ime_before_delivery_and_reopens_at_the_end() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let (outbox, inbox) = event_channel();
        outbox.push(packet(0x3042)).unwrap();
        drop(outbox);
        let mut open_at_delivery = Vec::new();
        let mut suspender = ImeSuspender::new(ime.clone());

        reinject_events(
            &inbox,
            QUICK,
            &mut suspender,
            || Some(1),
            |_| {
                open_at_delivery.push(ime.is_open(1));
                Ok(())
            },
        );

        assert_eq!(open_at_delivery, vec![Ok(false)]);
        assert_eq!(ime.set_calls(), vec![(1, false), (1, true)]);
    }

    #[test]
    fn ime_of_the_window_in_front_at_delivery_is_the_one_closed() {
        let ime = FakeIme::with_open(&[(1, true), (2, true)]);

        run_with_foreground(&[packet(0x3042)], &ime, || Some(2));

        assert_eq!(ime.set_calls(), vec![(2, false), (2, true)]);
    }

    #[test]
    fn backspace_alone_never_touches_the_ime() {
        let ime = FakeIme::with_open(&[(1, true)]);

        run(&[backspace(), backspace()], &ime);

        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn key_presses_are_discarded_once_no_target_app_is_in_front() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let events = [packet(0x3042), backspace()];

        let delivered = run_with_foreground(&events, &ime, || None);

        assert!(delivered.is_empty());
        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn key_releases_are_still_delivered_when_no_target_app_is_in_front() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let events = [released(packet(0x3042)), released(backspace())];

        let delivered = run_with_foreground(&events, &ime, || None);

        assert_eq!(delivered, events);
        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn delivery_resumes_when_a_target_app_comes_back_to_the_front() {
        let ime = FakeIme::with_open(&[(1, false)]);
        let events = [packet(0x3042), packet(0x3044), packet(0x3046)];
        let asked = Cell::new(0);

        let delivered = run_with_foreground(&events, &ime, || {
            asked.set(asked.get() + 1);
            (asked.get() != 2).then_some(1)
        });

        assert_eq!(delivered, vec![packet(0x3042), packet(0x3046)]);
    }

    #[test]
    fn a_rejected_event_does_not_stop_the_events_after_it() {
        let ime = FakeIme::with_open(&[(1, false)]);
        let (outbox, inbox) = event_channel();
        outbox.push(packet(0x3042)).unwrap();
        outbox.push(packet(0x3044)).unwrap();
        drop(outbox);
        let mut offered = Vec::new();
        let mut suspender = ImeSuspender::new(ime.clone());

        reinject_events(
            &inbox,
            QUICK,
            &mut suspender,
            || Some(1),
            |event| {
                offered.push(*event);
                Err(rejected(event))
            },
        );

        assert_eq!(offered, vec![packet(0x3042), packet(0x3044)]);
    }

    #[test]
    fn ime_is_reopened_after_the_queue_stays_empty_for_the_idle_time() {
        let ime = FakeIme::with_open(&[(1, true)]);
        let (outbox, inbox) = event_channel();
        outbox.push(packet(0x3042)).unwrap();
        let worker_ime = ime.clone();
        let pacing = Pacing {
            pace: NO_PACE,
            idle: SHORT_IDLE,
        };
        let worker = thread::spawn(move || {
            let mut suspender = ImeSuspender::new(worker_ime);
            reinject_events(&inbox, pacing, &mut suspender, || Some(1), |_| Ok(()));
        });

        let deadline = Instant::now() + REOPEN_DEADLINE;
        while ime.set_calls().len() < 2 && Instant::now() < deadline {
            thread::sleep(SHORT_IDLE);
        }
        let calls_while_channel_open = ime.set_calls();
        drop(outbox);
        worker.join().unwrap();

        assert_eq!(calls_while_channel_open, vec![(1, false), (1, true)]);
    }

    #[test]
    fn empty_queue_delivers_nothing_and_leaves_the_ime_alone() {
        let ime = FakeIme::with_open(&[(1, true)]);

        assert!(run(&[], &ime).is_empty());
        assert!(ime.set_calls().is_empty());
    }

    #[test]
    fn pending_is_set_while_an_event_waits_and_cleared_once_it_is_handled() {
        let (outbox, inbox) = event_channel();
        assert!(!outbox.has_pending());

        outbox.push(backspace()).unwrap();
        assert!(outbox.has_pending());

        inbox.recv_timeout(SHORT_IDLE).unwrap();
        assert!(outbox.has_pending());

        inbox.mark_done();
        assert!(!outbox.has_pending());
    }

    #[test]
    fn push_fails_and_leaves_nothing_pending_when_the_worker_is_gone() {
        let (outbox, inbox) = event_channel();
        drop(inbox);

        assert_eq!(outbox.push(backspace()), Err(QueueError::WorkerGone));
        assert!(!outbox.has_pending());
    }

    #[test]
    fn losses_report_is_empty_when_everything_was_delivered() {
        let mut losses = Losses::default();

        losses.record(Outcome::Delivered);

        assert!(losses.take_report().is_empty());
    }

    #[test]
    fn losses_report_counts_discards_and_failures_then_starts_over() {
        let mut losses = Losses::default();
        losses.record(Outcome::Discarded);
        losses.record(Outcome::Discarded);
        losses.record(Outcome::Failed(rejected(&backspace())));

        let report = losses.take_report();

        assert_eq!(report.len(), 2);
        assert!(report[0].contains("2 件") && report[0].contains("捨てました"));
        assert!(report[1].contains("1 件") && report[1].contains("Win32 エラー 5"));
        assert!(losses.take_report().is_empty());
    }

    #[test]
    fn error_messages_say_what_failed_and_why() {
        let press = rejected(&backspace()).to_string();
        let release = rejected(&released(backspace())).to_string();

        assert!(press.contains("0x08") && press.contains("押下"));
        assert!(release.contains("解放") && release.contains("Win32 エラー 5"));
        let unexplained = InjectError {
            vk: VK_BACK,
            up: false,
            os_code: 0,
        }
        .to_string();
        assert!(unexplained.contains("高い権限"));
        assert!(QueueError::WorkerNotRunning
            .to_string()
            .contains("動いていません"));
        assert!(QueueError::WorkerGone.to_string().contains("異常終了"));
    }

    #[test]
    fn unicode_input_carries_the_character_in_the_scan_code() {
        let input = build_input(&packet(0x3042));
        // SAFETY: build_input はキーボード入力として組み立てるので ki が有効。
        let ki = unsafe { input.Anonymous.ki };

        assert_eq!(ki.wScan, 0x3042);
        assert_eq!(ki.dwFlags, KEYEVENTF_UNICODE);
        assert_eq!(ki.dwExtraInfo, MAGIC);
    }

    #[test]
    fn backspace_release_keeps_the_virtual_key_and_scan_code() {
        let input = build_input(&released(backspace()));
        // SAFETY: build_input はキーボード入力として組み立てるので ki が有効。
        let ki = unsafe { input.Anonymous.ki };

        assert_eq!(ki.wVk, VIRTUAL_KEY(VK_BACK as u16));
        assert_eq!(ki.wScan, BACKSPACE_SCAN as u16);
        assert_eq!(ki.dwFlags, KEYEVENTF_KEYUP);
    }

    #[test]
    fn extended_key_keeps_its_extended_flag() {
        let input = build_input(&InjectEvent {
            vk: VK_RIGHT,
            scan: 0x4D,
            up: false,
            extended: true,
        });
        // SAFETY: build_input はキーボード入力として組み立てるので ki が有効。
        let ki = unsafe { input.Anonymous.ki };

        assert_eq!(ki.wVk, VIRTUAL_KEY(VK_RIGHT as u16));
        assert_eq!(ki.dwFlags, KEYEVENTF_EXTENDEDKEY);
        assert_eq!(ki.dwExtraInfo, MAGIC);
    }

    #[test]
    fn ordinary_key_is_built_without_the_unicode_flag() {
        let input = build_input(&InjectEvent {
            vk: VK_RETURN,
            scan: 0x1C,
            up: false,
            extended: false,
        });
        // SAFETY: build_input はキーボード入力として組み立てるので ki が有効。
        let ki = unsafe { input.Anonymous.ki };

        assert_eq!(ki.wVk, VIRTUAL_KEY(VK_RETURN as u16));
        assert_eq!(ki.dwFlags, KEYBD_EVENT_FLAGS(0));
    }
}
