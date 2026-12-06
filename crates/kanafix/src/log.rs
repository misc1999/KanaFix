//! 標準エラーへの通知。

use std::fmt;
use std::io::Write as _;

/// 標準エラーへ 1 行書く。書き込めなくても呼び出し元は止めない。
pub(crate) fn warn(message: fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_returns_even_for_an_empty_message() {
        warn(format_args!(""));
        warn(format_args!("{}", "通知"));
    }
}
