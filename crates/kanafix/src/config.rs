//! `kanafix.toml` の読み込みと、初回起動時の既定設定生成。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::log;

/// `pace_ms` に設定できる上限（ミリ秒）。
pub(crate) const MAX_PACE_MS: u64 = 1000;

#[derive(Serialize, Deserialize)]
pub(crate) struct Config {
    /// 補正対象とするプロセスの実行ファイル名（大小無視）。
    pub(crate) apps: Vec<String>,
    /// 再注入イベント間の間隔（ミリ秒）。
    pub(crate) pace_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            apps: vec!["notepad.exe".to_string()],
            pace_ms: 6,
        }
    }
}

fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("kanafix.toml")))
        .unwrap_or_else(|| PathBuf::from("kanafix.toml"))
}

/// exe と同じフォルダーの設定を読み込む。
pub(crate) fn load_config() -> Config {
    load_config_from(&config_path())
}

/// `path` の設定を読み込む。ファイルが無ければ既定値を書き出してそれを使う。
/// ファイルがあるのに読めない、または内容が不正なら、書き換えずに既定値を使う。
fn load_config_from(path: &Path) -> Config {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_config(path, &text),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let config = Config::default();
            write_default_config(path, &config);
            config
        }
        Err(e) => {
            log::warn(format_args!(
                "設定ファイル {} を読めませんでした: {e}（ファイルは書き換えず、既定値を使用。\
                 文字コードは UTF-8 で保存してください）",
                path.display()
            ));
            Config::default()
        }
    }
}

/// 設定ファイルの内容を解釈する。不正なら既定値を使う。
fn parse_config(path: &Path, text: &str) -> Config {
    match toml::from_str::<Config>(text) {
        Ok(config) => limit_pace(path, config),
        Err(e) => {
            log::warn(format_args!(
                "設定ファイル {} が不正です: {e}（既定値を使用）",
                path.display()
            ));
            Config::default()
        }
    }
}

/// `pace_ms` が上限を超えていれば上限に丸める。
fn limit_pace(path: &Path, config: Config) -> Config {
    if config.pace_ms <= MAX_PACE_MS {
        return config;
    }
    log::warn(format_args!(
        "設定ファイル {} の pace_ms = {} は上限 {MAX_PACE_MS} を超えています（{MAX_PACE_MS} を使用）",
        path.display(),
        config.pace_ms
    ));
    Config {
        pace_ms: MAX_PACE_MS,
        ..config
    }
}

/// 既定設定をファイルへ書き出す。失敗しても続行するが、原因は通知する。
fn write_default_config(path: &Path, config: &Config) {
    let text = match toml::to_string_pretty(config) {
        Ok(text) => text,
        Err(e) => {
            log::warn(format_args!("既定設定の生成に失敗しました: {e}"));
            return;
        }
    };
    match std::fs::write(path, text) {
        Ok(()) => log::warn(format_args!(
            "既定の設定ファイルを生成しました: {}",
            path.display()
        )),
        Err(e) => log::warn(format_args!(
            "設定ファイル {} を書き出せませんでした: {e}",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テストごとに空のフォルダーを作り、その中の設定ファイルのパスを返す。
    fn fresh_config_path(test_name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kanafix-config-test-{}-{test_name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("kanafix.toml")
    }

    #[test]
    fn missing_file_is_created_with_the_defaults() {
        let path = fresh_config_path("missing");

        let config = load_config_from(&path);

        assert_eq!(config.apps, Config::default().apps);
        let written: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.pace_ms, Config::default().pace_ms);
    }

    #[test]
    fn existing_file_is_read_as_written() {
        let path = fresh_config_path("existing");
        std::fs::write(&path, "apps = [\"code.exe\"]\npace_ms = 12\n").unwrap();

        let config = load_config_from(&path);

        assert_eq!(config.apps, vec!["code.exe".to_string()]);
        assert_eq!(config.pace_ms, 12);
    }

    #[test]
    fn file_that_is_not_utf8_is_left_untouched_and_defaults_are_used() {
        let path = fresh_config_path("not-utf8");
        let shift_jis = b"# \x90\xdd\x92\xe8\napps = [\"code.exe\"]\npace_ms = 12\n";
        std::fs::write(&path, shift_jis).unwrap();

        let config = load_config_from(&path);

        assert_eq!(config.apps, Config::default().apps);
        assert_eq!(std::fs::read(&path).unwrap(), shift_jis);
    }

    #[test]
    fn invalid_file_is_left_untouched_and_defaults_are_used() {
        let path = fresh_config_path("invalid");
        std::fs::write(&path, "apps = 42").unwrap();

        let config = load_config_from(&path);

        assert_eq!(config.pace_ms, Config::default().pace_ms);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "apps = 42");
    }

    #[test]
    fn unreadable_path_does_not_create_a_file() {
        let path = fresh_config_path("directory");
        std::fs::create_dir(&path).unwrap();

        let config = load_config_from(&path);

        assert_eq!(config.apps, Config::default().apps);
        assert!(path.is_dir());
    }

    #[test]
    fn pace_at_the_limit_is_kept_and_pace_above_it_is_lowered() {
        let path = Path::new("kanafix.toml");
        let at_limit = parse_config(path, "apps = []\npace_ms = 1000");
        let above = parse_config(path, "apps = []\npace_ms = 1001");
        let huge = parse_config(path, "apps = []\npace_ms = 9223372036854775807");

        assert_eq!(at_limit.pace_ms, MAX_PACE_MS);
        assert_eq!(above.pace_ms, MAX_PACE_MS);
        assert_eq!(huge.pace_ms, MAX_PACE_MS);
    }

    #[test]
    fn zero_pace_is_accepted() {
        let config = parse_config(Path::new("kanafix.toml"), "apps = []\npace_ms = 0");

        assert_eq!(config.pace_ms, 0);
    }

    #[test]
    fn default_config_targets_notepad() {
        let config = Config::default();
        assert_eq!(config.apps, vec!["notepad.exe".to_string()]);
        assert_eq!(config.pace_ms, 6);
    }

    #[test]
    fn config_round_trips_through_toml() {
        let original = Config::default();
        let text = toml::to_string_pretty(&original).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.apps, original.apps);
        assert_eq!(parsed.pace_ms, original.pace_ms);
    }

    #[test]
    fn invalid_toml_is_rejected() {
        let result: std::result::Result<Config, _> = toml::from_str("apps = 42");
        assert!(result.is_err());
    }
}
