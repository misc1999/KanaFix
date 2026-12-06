//! WH_KEYBOARD_LL フックの設置と、対象イベントの横取り。

use std::sync::OnceLock;

use anyhow::Context as _;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, WH_KEYBOARD_LL, WM_KEYUP,
    WM_SYSKEYUP,
};

use crate::foreground::target_foreground_window;
use crate::inject::{has_pending, send_event, InjectEvent, QueueError};
use crate::keys::{MAGIC, VK_BACK, VK_PACKET};
use crate::log;

/// `vk` を横取りして列に並べるキーか。RDP が送る 2 種類に加え、
/// 再注入待ちが残っている間は他のキーも順序を保つために並べる。
fn is_paced_key(vk: u32, has_pending: bool) -> bool {
    vk == VK_PACKET || vk == VK_BACK || has_pending
}

/// イベントを横取りする場面か。並べるキーで前面が補正対象アプリのとき横取りする。
/// 再注入待ちが残っている間の解放は、押下より先に届かないよう前面を問わず横取りする。
fn should_pace(
    vk: u32,
    up: bool,
    has_pending: bool,
    target_in_front: impl FnOnce() -> bool,
) -> bool {
    is_paced_key(vk, has_pending) && ((has_pending && up) || target_in_front())
}

/// ワーカーへ渡せず素通しにした最初の原因。
static FIRST_QUEUE_FAILURE: OnceLock<QueueError> = OnceLock::new();

/// 素通しにした入力があったなら、その原因を通知する。
fn report_queue_failure() {
    if let Some(error) = FIRST_QUEUE_FAILURE.get() {
        log::warn(format_args!(
            "入力を再注入の列に並べられず、途中から補正せずそのまま通していました: {error}"
        ));
    }
}

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: HC_ACTION のとき lParam は OS が渡す有効な KBDLLHOOKSTRUCT を指す。
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let up = matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP);
        let target_in_front = || target_foreground_window().is_some();
        if kb.dwExtraInfo != MAGIC && should_pace(kb.vkCode, up, has_pending(), target_in_front) {
            let queued = send_event(InjectEvent {
                vk: kb.vkCode,
                scan: kb.scanCode,
                up,
                extended: kb.flags.0 & LLKHF_EXTENDED.0 != 0,
            });
            match queued {
                Ok(()) => return LRESULT(1),
                Err(error) => {
                    let _ = FIRST_QUEUE_FAILURE.set(error);
                }
            }
        }
    }
    // SAFETY: 元の引数をそのまま次フックへ転送するのは常に有効。
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// WM_QUIT が届くまで、呼び出したスレッドのメッセージを処理する。
fn pump_messages() -> anyhow::Result<()> {
    let mut message = MSG::default();
    loop {
        // SAFETY: `message` は呼び出しの間有効なローカル変数。
        let received = unsafe { GetMessageW(&mut message, None, 0, 0) };
        match received.0 {
            0 => return Ok(()),
            -1 => {
                return Err(windows::core::Error::from_thread())
                    .context("メッセージの取得 (GetMessageW) に失敗")
            }
            _ => {
                // SAFETY: `message` は GetMessageW が埋めた有効なメッセージ。
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

/// フックを設置し、メッセージループを回す。終了時にフックを解除する。
pub(crate) fn run() -> anyhow::Result<()> {
    // SAFETY: モジュールハンドルは現在のプロセス、ll_proc はプロセス存続中に
    // 有効な関数ポインタ。
    let hook = unsafe {
        let hinstance = GetModuleHandleW(None).context("GetModuleHandleW に失敗")?;
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), Some(hinstance.into()), 0)
            .context("SetWindowsHookExW に失敗")?
    };

    let pumped = pump_messages();
    report_queue_failure();

    // SAFETY: `hook` は上で設置した有効なフック。
    if let Err(error) = unsafe { UnhookWindowsHookEx(hook) } {
        log::warn(format_args!(
            "キーボードフックを解除できませんでした: {error}"
        ));
    }
    pumped
}

#[cfg(test)]
mod tests {
    use super::*;

    const VK_RETURN: u32 = 0x0D;

    #[test]
    fn rdp_keys_are_paced_even_when_nothing_is_waiting() {
        assert!(is_paced_key(VK_PACKET, false));
        assert!(is_paced_key(VK_BACK, false));
    }

    #[test]
    fn other_keys_pass_through_when_nothing_is_waiting() {
        assert!(!is_paced_key(VK_RETURN, false));
    }

    #[test]
    fn other_keys_join_the_queue_while_events_are_waiting() {
        assert!(is_paced_key(VK_RETURN, true));
    }

    #[test]
    fn rdp_key_is_taken_only_while_a_target_app_is_in_front() {
        assert!(should_pace(VK_PACKET, false, false, || true));
        assert!(!should_pace(VK_PACKET, false, false, || false));
        assert!(!should_pace(VK_PACKET, true, false, || false));
    }

    #[test]
    fn release_is_taken_while_events_wait_even_without_a_target_app_in_front() {
        assert!(should_pace(VK_RETURN, true, true, || false));
        assert!(should_pace(VK_BACK, true, true, || false));
    }

    #[test]
    fn press_is_not_taken_while_events_wait_if_no_target_app_is_in_front() {
        assert!(!should_pace(VK_RETURN, false, true, || false));
    }

    #[test]
    fn other_key_is_left_alone_without_asking_which_app_is_in_front() {
        let left_alone = !should_pace(VK_RETURN, false, false, || {
            panic!("前面のアプリを調べてはいけない")
        });

        assert!(left_alone);
    }
}
