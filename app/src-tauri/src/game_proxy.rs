//! Configuration for the Minecraft process only. Launcher HTTP clients never see this data.
use crate::Res;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::Manager;

const AGENT: &[u8] = include_bytes!("../../../game-proxy/target/scam-game-proxy.jar");
static SAVE: Mutex<()> = Mutex::new(());

#[derive(Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    None,
    System,
    Http,
    Socks5,
}

impl Mode {
    fn id(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::System => "system",
            Self::Http => "http",
            Self::Socks5 => "socks5",
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxySettings {
    mode: Mode,
    host: String,
    port: u16,
    username: String,
    has_password: bool,
}

impl ProxySettings {
    fn normalize(&mut self) -> Res<()> {
        if matches!(self.mode, Mode::None | Mode::System) {
            *self = Self {
                mode: self.mode,
                ..Default::default()
            };
            return Ok(());
        }
        let host = self.host.trim();
        let host = if let Some(v) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if v.parse::<std::net::Ipv6Addr>().is_err() {
                return Err("Неверный IPv6-адрес".into());
            }
            v
        } else {
            host
        };
        if host.parse::<IpAddr>().is_err()
            && (host.len() > 253
                || host
                    .split('.')
                    .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
                || host.split('.').any(|s| {
                    s.is_empty()
                        || s.len() > 63
                        || s.starts_with('-')
                        || s.ends_with('-')
                        || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }))
        {
            return Err("Укажи IP или имя прокси без схемы, порта и пути".into());
        }
        self.host = host.to_ascii_lowercase();
        if self.port == 0 {
            return Err("Порт должен быть от 1 до 65535".into());
        }
        if self.username.len() > 255
            || self.username.chars().any(char::is_control)
            || (self.mode == Mode::Http && self.username.contains(':'))
        {
            return Err("Проверь имя пользователя прокси".into());
        }
        Ok(())
    }

    fn credential(&self) -> Res<keyring::Entry> {
        let id = format!(
            "{}://{}:{}/{}",
            self.mode.id(),
            self.host,
            self.port,
            self.username
        );
        keyring::Entry::new(
            "ru.semakol.scamlauncher.game-proxy",
            &scam_core::hash::sha1_bytes(id.as_bytes()),
        )
        .map_err(|_| "Системное хранилище паролей недоступно".into())
    }

    fn validate_password(&self, password: &str) -> Res<()> {
        if password.len() > 255 || password.contains('\0') {
            return Err(
                "Пароль прокси не должен превышать 255 байт или содержать нулевой байт".into(),
            );
        }
        if self.username.is_empty() != password.is_empty() {
            return Err("Заполни и имя, и пароль или оставь оба поля пустыми".into());
        }
        Ok(())
    }

    fn input(&self, password: &str) -> Res<Vec<u8>> {
        self.validate_password(password)?;
        let mut data = Vec::new();
        for field in [
            self.mode.id(),
            &self.host,
            &self.port.to_string(),
            &self.username,
            password,
        ] {
            data.extend_from_slice(&(field.len() as u16).to_be_bytes());
            data.extend_from_slice(field.as_bytes());
        }
        Ok(data)
    }
}

fn config_path(app: &tauri::AppHandle) -> Res<PathBuf> {
    Ok(app
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?
        .join("game-proxy.json"))
}

fn load(path: &Path) -> Res<ProxySettings> {
    match fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)
            .map_err(|_| "Не удалось прочитать game-proxy.json. Сохрани настройки заново.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProxySettings::default()),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub fn get_game_proxy(app: tauri::AppHandle) -> Res<ProxySettings> {
    load(&config_path(&app)?)
}

#[tauri::command]
pub fn save_game_proxy(
    app: tauri::AppHandle,
    mut config: ProxySettings,
    password: Option<String>,
) -> Res<ProxySettings> {
    let _guard = SAVE.lock().map_err(|_| "Ошибка сохранения прокси")?;
    let path = config_path(&app)?;
    let old = load(&path).unwrap_or_default();
    config.normalize()?;
    config.has_password = !config.username.is_empty();
    if let Some(ref pw) = password {
        config.validate_password(pw)?;
    } else if config.has_password && config != old {
        return Err("Введи пароль для нового прокси".into());
    }
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if let Some(pw) = password.filter(|_| config.has_password) {
        config
            .credential()?
            .set_password(&pw)
            .map_err(|_| "Не удалось сохранить пароль в системном хранилище")?;
    }
    fs::rename(tmp, path).map_err(|e| e.to_string())?;
    if old.has_password
        && old != config
        && let Ok(entry) = old.credential()
    {
        let _ = entry.delete_credential();
    }
    Ok(config)
}

/// Write the bundled agent into the private instance state, never mods/ or launcher settings.
pub fn prepare(
    app: &tauri::AppHandle,
    game_dir: &Path,
    args: &mut Vec<String>,
) -> Res<Option<Vec<u8>>> {
    let mut config = load(&config_path(app)?)?;
    config.normalize()?;
    if config.mode == Mode::None {
        return Ok(None);
    }
    let pw = if config.has_password {
        config
            .credential()?
            .get_password()
            .map_err(|_| "Не удалось получить пароль прокси. Введи его заново в настройках.")?
    } else {
        String::new()
    };
    let input = config.input(&pw)?;
    let relative = format!(
        ".scam/proxy/{}/scam-game-proxy.jar",
        scam_core::hash::sha1_bytes(AGENT)
    );
    let path = game_dir.join(&relative);
    if !fs::read(&path).is_ok_and(|b| b == AGENT) {
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("jar.tmp");
        fs::write(&tmp, AGENT).map_err(|e| e.to_string())?;
        fs::rename(tmp, path).map_err(|e| e.to_string())?;
    }
    if config.mode == Mode::System {
        args.push("-Djava.net.useSystemProxies=true".into());
    }
    args.push(format!("-javaagent:{relative}"));
    Ok(Some(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_by_default_and_no_credentials_in_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = load(&dir.path().join("missing")).unwrap();
        assert!(s.mode == Mode::None);
        s.mode = Mode::Socks5;
        s.host = "[::1]".into();
        s.port = 1080;
        s.username = "player".into();
        s.normalize().unwrap();
        assert_eq!(s.host, "::1");
        assert!(s.input("").is_err());
        assert!(s.input("пароль").unwrap().ends_with("пароль".as_bytes()));
        assert!(!serde_json::to_string(&s).unwrap().contains("пароль"));
        s.mode = Mode::System;
        s.normalize().unwrap();
        assert!(s.username.is_empty() && s.host.is_empty());
    }

    #[test]
    fn rejects_invalid_endpoints() {
        for host in [
            "",
            "127.0.0.666",
            "https://test",
            "my.host:80",
            "me@host",
            "a..b",
            "host/name",
        ] {
            let mut s = ProxySettings {
                mode: Mode::Http,
                host: host.into(),
                port: 8080,
                ..Default::default()
            };
            assert!(s.normalize().is_err());
        }
    }
}
