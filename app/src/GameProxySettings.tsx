import { useEffect, useState, type FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";

const modes = [
  ["system", "Системные параметры"],
  ["none", "Не использовать"],
  ["socks5", "SOCKS5"],
  ["http", "HTTP"],
] as const;

type Mode = (typeof modes)[number][0];
interface Config {
  mode: Mode;
  host: string;
  port: number;
  username: string;
  hasPassword: boolean;
}

const empty: Config = { mode: "none", host: "", port: 0, username: "", hasPassword: false };

export default function GameProxySettings() {
  const [saved, setSaved] = useState(empty);
  const [draft, setDraft] = useState(empty);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  useEffect(() => {
    let alive = true;
    invoke<Config>("get_game_proxy")
      .then((c) => { if (alive) { setSaved(c); setDraft(c); } })
      .catch((e) => { if (alive) setError(String(e)); })
      .finally(() => { if (alive) setBusy(false); });
    return () => { alive = false; };
  }, []);

  const manual = draft.mode === "http" || draft.mode === "socks5";
  const same = draft.mode === saved.mode && draft.host === saved.host &&
    draft.port === saved.port && draft.username === saved.username;
  const reuse = same && saved.hasPassword && !password;
  const changed = !same || password !== "";

  function edit(patch: Partial<Config>) {
    setError("");
    setNotice("");
    setDraft({ ...draft, ...patch });
  }

  function select(mode: Mode) {
    if (mode === draft.mode) return;
    setPassword("");
    if (mode === saved.mode) {
      edit(saved);
    } else if (mode === "http" || mode === "socks5") {
      edit({ ...empty, mode, host: draft.host, port: mode === "http" ? 8080 : 1080 });
    } else {
      edit({ ...empty, mode });
    }
  }

  async function save(e: FormEvent) {
    e.preventDefault();
    setBusy(true);
    setError("");
    try {
      const c = await invoke<Config>("save_game_proxy", {
        config: draft, password: reuse ? null : password,
      });
      setSaved(c);
      setDraft(c);
      setPassword("");
      setNotice("Сохранено. Применится при следующем запуске игры.");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <form className="card game-proxy" onSubmit={save} autoComplete="off">
      <h2>Прокси-сервер Minecraft</h2>
      <p className="muted small">
        Для всех сборок. Действует на список серверов в игре, прямое подключение и автозаход.
        Лаунчер использует своё обычное соединение.
      </p>
      <fieldset disabled={busy}>
        <legend>Тип подключения</legend>
        <div className="proxy-modes">
          {modes.map(([mode, label]) => (
            <label key={mode} className={draft.mode === mode ? "selected" : ""}>
              <input type="radio" name="gameProxy" value={mode} checked={draft.mode === mode}
                onChange={() => select(mode)} />
              {label}
            </label>
          ))}
        </div>
        {manual && (
          <>
            <div className="proxy-address">
              <label className="field">
                Адрес прокси
                <input className="text" value={draft.host} required placeholder="127.0.0.1"
                  spellCheck={false} maxLength={253}
                  onChange={(e) => { setPassword(""); edit({ host: e.target.value }); }} />
              </label>
              <label className="field">
                Порт
                <input className="text" type="number" required min={1} max={65535}
                  value={draft.port || ""} onChange={(e) => { setPassword(""); edit({ port: Number(e.target.value) }); }} />
              </label>
            </div>
            <div className="proxy-auth">
              <label className="field">
                Имя пользователя
                <input className="text" autoComplete="off" spellCheck={false} required={!!password}
                  placeholder="Необязательно" value={draft.username} maxLength={255}
                  onChange={(e) => edit({ username: e.target.value })} />
              </label>
              <label className="field">
                Пароль
                <input className="text" type="password" autoComplete="new-password"
                  placeholder={reuse ? "Сохранён в системе" : "Необязательно"} value={password}
                  required={!!draft.username && !reuse} maxLength={255}
                  onChange={(e) => { setError(""); setNotice(""); setPassword(e.target.value); }} />
              </label>
            </div>
            <p className="muted small">Пароль хранится в системе. Для подключения без авторизации оставь оба поля пустыми.</p>
          </>
        )}
        {draft.mode === "system" && <p className="muted small">Если Java не найдёт системный прокси, игра подключится напрямую.</p>}
        {error && <div role="alert" className="load-error">{error}</div>}
        <div className="row">
          <button type="submit" disabled={busy || (!changed && !error)}>Сохранить прокси</button>
          {changed && <button type="button" className="ghost" onClick={() => { edit(saved); setPassword(""); }}>Отменить</button>}
          {notice && <span className="small" role="status">{notice}</span>}
        </div>
      </fieldset>
    </form>
  );
}
