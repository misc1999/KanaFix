//! Ctrl+C やコンソールを閉じる操作を、メッセージループの終了に変える。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

/// 終了処理が済むのを待つ上限。
const FINISH_WAIT: Duration = Duration::from_secs(3);

/// メッセージループを回すスレッドの ID。
static LOOP_THREAD: AtomicU32 = AtomicU32::new(0);
/// 終了処理が済んだか。
static FINISHED: Mutex<bool> = Mutex::new(false);
/// `FINISHED` が変わったことの知らせ。
static FINISHED_CHANGED: Condvar = Condvar::new();

/// 終了処理が済むか、上限時間が過ぎるまで待つ。
fn wait_until_finished(limit: Duration) -> bool {
    let finished = FINISHED.lock().unwrap_or_else(PoisonError::into_inner);
    let (finished, _) = FINISHED_CHANGED
        .wait_timeout_while(finished, limit, |done| !*done)
        .unwrap_or_else(PoisonError::into_inner);
    *finished
}

unsafe extern "system" fn on_console_event(_ctrl_type: u32) -> BOOL {
    let thread = LOOP_THREAD.load(Ordering::SeqCst);
    // SAFETY: PostThreadMessageW はスレッド ID と値だけを受け取り、ポインタを渡さない。
    let posted = unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
    if posted.is_err() {
        return BOOL(0);
    }
    wait_until_finished(FINISH_WAIT);
    BOOL(1)
}

/// 呼び出したスレッドのメッセージループを、コンソールの終了操作で止めるようにする。
pub(crate) fn install() -> anyhow::Result<()> {
    // SAFETY: GetCurrentThreadId は引数を取らず常に成功する。
    LOOP_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    // SAFETY: on_console_event はプロセス存続中に有効な関数ポインタ。
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) }
        .context("コンソールの終了操作を受け取る設定 (SetConsoleCtrlHandler) に失敗")
}

/// 終了処理が済んだことを、待っている終了操作の受け手に知らせる。
pub(crate) fn mark_finished() {
    *FINISHED.lock().unwrap_or_else(PoisonError::into_inner) = true;
    FINISHED_CHANGED.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_gives_up_after_the_limit_and_succeeds_once_finished() {
        assert!(!wait_until_finished(Duration::from_millis(10)));

        mark_finished();

        assert!(wait_until_finished(Duration::from_millis(10)));
    }
}
