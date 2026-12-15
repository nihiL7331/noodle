use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::{moodle, paths};

pub const DESKTOP_FILE_NAME: &str = "noodle-auth.desktop";
pub const PRIMARY_SCHEME: &str = moodle::DEFAULT_SSO_URL_SCHEME;
pub const FALLBACK_SCHEME: &str = "moodlemobile";

const MAX_CALLBACK_BYTES: u64 = 16 * 1024;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_IO_TIMEOUT: Duration = Duration::from_secs(2);

pub fn format_desktop_entry(exe_path: &Path) -> String {
    let formatted_exe = format_exec_token(exe_path);
    format!(
        "\
[Desktop Entry]
Type=Application
Name=Noodle
Comment=Moodle terminal client sign-in handler
Exec={formatted_exe} auth-callback %u
Terminal=false
NoDisplay=true
StartupNotify=false
MimeType=x-scheme-handler/{PRIMARY_SCHEME};x-scheme-handler/{FALLBACK_SCHEME};
"
    )
}

fn format_exec_token(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let is_simple = !raw.is_empty()
        && !raw.chars().any(|ch| {
            ch.is_ascii_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '\\'
                        | '$'
                        | '`'
                        | ';'
                        | '&'
                        | '|'
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '*'
                        | '?'
                        | '~'
                        | '='
                        | '%'
                )
        });
    if is_simple {
        return raw.into_owned();
    }

    let mut escaped = String::with_capacity(raw.len() + 4);
    escaped.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' | '"' | '`' | '$' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '%' => escaped.push_str("%%"),
            _ => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(target_os = "linux")]
pub fn ensure_scheme_handler_registered() -> Result<(), String> {
    let exe_path =
        env::current_exe().map_err(|err| format!("could not locate noodle executable: {err}"))?;
    let exe_path = fs::canonicalize(&exe_path).unwrap_or(exe_path);

    let apps_dir = paths::applications_dir()
        .ok_or_else(|| "could not resolve XDG applications directory".to_owned())?;
    let desktop_path = apps_dir.join(DESKTOP_FILE_NAME);
    let content = format_desktop_entry(&exe_path);

    let needs_write = match fs::read_to_string(&desktop_path) {
        Ok(existing) => existing != content,
        Err(_) => true,
    };
    if needs_write {
        paths::write_atomic(&desktop_path, content.as_bytes(), false).map_err(|err| {
            format!(
                "could not write desktop handler {}: {err}",
                desktop_path.display()
            )
        })?;
    }

    let primary_mime = format!("x-scheme-handler/{PRIMARY_SCHEME}");
    set_default_handler(&primary_mime, DESKTOP_FILE_NAME)?;

    let fallback_mime = format!("x-scheme-handler/{FALLBACK_SCHEME}");
    if matches!(
        query_default_handler(&fallback_mime).as_deref(),
        None | Some(DESKTOP_FILE_NAME)
    ) {
        let _ = set_default_handler(&fallback_mime, DESKTOP_FILE_NAME);
    }

    let _ = Command::new("update-desktop-database")
        .arg(&apps_dir)
        .output();

    match query_default_handler(&primary_mime).as_deref() {
        Some(DESKTOP_FILE_NAME) => Ok(()),
        Some(other) => Err(format!(
            "{primary_mime} is handled by '{other}' instead of {DESKTOP_FILE_NAME}"
        )),
        None => Err(format!(
            "could not verify {primary_mime} desktop handler registration"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn ensure_scheme_handler_registered() -> Result<(), String> {
    Err("automatic browser callback is currently supported on Linux".into())
}

#[cfg(target_os = "linux")]
fn set_default_handler(mime: &str, desktop_file: &str) -> Result<(), String> {
    match Command::new("xdg-mime")
        .args(["default", desktop_file, mime])
        .output()
    {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => {
            if let Ok(gio_out) = Command::new("gio")
                .args(["mime", mime, desktop_file])
                .output()
                && gio_out.status.success()
            {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "xdg-mime failed to register {mime}: {}",
                stderr.trim()
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to run xdg-mime: {err}")),
    }

    match Command::new("gio")
        .args(["mime", mime, desktop_file])
        .output()
    {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("gio mime failed for {mime}: {}", stderr.trim()))
        }
        Err(err) => Err(format!(
            "neither xdg-mime nor gio is available to register {mime}: {err}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn query_default_handler(mime: &str) -> Option<String> {
    if let Ok(output) = Command::new("xdg-mime")
        .args(["query", "default", mime])
        .output()
        && output.status.success()
    {
        let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !value.is_empty() {
            return Some(value);
        }
    }

    if let Ok(output) = Command::new("gio").args(["mime", mime]).output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some((_, rest)) = line.split_once(':') {
                let candidate = rest.trim();
                if candidate.ends_with(".desktop") {
                    return Some(candidate.to_owned());
                }
            }
        }
    }

    None
}

#[cfg(unix)]
mod ipc {
    use std::os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    };

    use super::*;

    pub struct CallbackListener {
        path: PathBuf,
        listener: UnixListener,
        inode: Option<(u64, u64)>,
    }

    impl CallbackListener {
        pub fn bind() -> io::Result<Self> {
            let path = paths::auth_socket_path()
                .ok_or_else(|| io::Error::other("Set XDG_RUNTIME_DIR, XDG_DATA_HOME, or HOME"))?;
            Self::bind_at(path)
        }

        pub fn bind_at(path: PathBuf) -> io::Result<Self> {
            let parent = path.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("socket path has no parent directory: {}", path.display()),
                )
            })?;
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));

            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }

            let listener = UnixListener::bind(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            let inode = fs::metadata(&path)
                .ok()
                .map(|meta| (meta.dev(), meta.ino()));

            Ok(Self {
                path,
                listener,
                inode,
            })
        }

        pub async fn wait_for_callback(&self, timeout: Duration) -> Result<String, String> {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                match self.listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(ACCEPT_IO_TIMEOUT));
                        let _ = stream.set_write_timeout(Some(ACCEPT_IO_TIMEOUT));

                        let mut line = String::new();
                        let read_result = {
                            let mut reader = BufReader::new((&mut stream).take(MAX_CALLBACK_BYTES));
                            reader.read_line(&mut line)
                        };

                        match read_result {
                            Ok(0) => {
                                let _ = stream.write_all(b"ERR: empty callback payload\n");
                                let _ = stream.flush();
                            }
                            Ok(_) => {
                                let trimmed = line.trim();
                                if moodle::parse_token_input(trimmed).is_ok() {
                                    let _ = stream.write_all(b"OK\n");
                                    let _ = stream.flush();
                                    return Ok(trimmed.to_owned());
                                }
                                let _ = stream.write_all(b"ERR: invalid callback token\n");
                                let _ = stream.flush();
                            }
                            Err(err) => {
                                let _ = stream.write_all(
                                    format!("ERR: failed to read payload: {err}\n").as_bytes(),
                                );
                                let _ = stream.flush();
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        if tokio::time::Instant::now() >= deadline {
                            return Err("timed out waiting for browser sign-in callback".into());
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(err) => {
                        return Err(format!("callback listener failed: {err}"));
                    }
                }
            }
        }
    }

    impl Drop for CallbackListener {
        fn drop(&mut self) {
            if let Some((expected_dev, expected_ino)) = self.inode
                && let Ok(meta) = fs::metadata(&self.path)
                && (meta.dev(), meta.ino()) == (expected_dev, expected_ino)
            {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    pub fn send_callback(callback_url: &str) -> Result<(), String> {
        let path = paths::auth_socket_path().ok_or_else(|| {
            "could not resolve noodle auth socket path (Set XDG_RUNTIME_DIR, XDG_DATA_HOME, or HOME)"
                .to_owned()
        })?;
        send_callback_to(&path, callback_url)
    }

    pub fn send_callback_to(path: &Path, callback_url: &str) -> Result<(), String> {
        let trimmed = callback_url.trim();
        if trimmed.is_empty() {
            return Err("callback URL cannot be empty".into());
        }
        if trimmed.contains(['\r', '\n']) {
            return Err("callback URL contains invalid newline characters".into());
        }
        moodle::parse_token_input(trimmed).map_err(|err| format!("invalid callback URL: {err}"))?;

        let mut stream = UnixStream::connect(path).map_err(|err| {
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) {
                "no active `noodle auth` session is waiting for a sign-in callback (run `noodle auth <url>` first)"
                    .to_owned()
            } else {
                format!(
                    "could not connect to noodle auth socket {}: {err}",
                    path.display()
                )
            }
        })?;

        stream
            .set_read_timeout(Some(SOCKET_IO_TIMEOUT))
            .map_err(|err| format!("failed to configure callback socket timeout: {err}"))?;
        stream
            .set_write_timeout(Some(SOCKET_IO_TIMEOUT))
            .map_err(|err| format!("failed to configure callback socket timeout: {err}"))?;

        stream
            .write_all(format!("{trimmed}\n").as_bytes())
            .map_err(|err| format!("failed to send callback URL: {err}"))?;
        stream
            .flush()
            .map_err(|err| format!("failed to flush callback URL: {err}"))?;
        let _ = stream.shutdown(Shutdown::Write);

        let mut response = String::new();
        BufReader::new(stream.take(4096))
            .read_line(&mut response)
            .map_err(|err| format!("failed to read acknowledgement from `noodle auth`: {err}"))?;
        let reply = response.trim();
        if reply.starts_with("OK") {
            Ok(())
        } else if reply.is_empty() {
            Err("`noodle auth` closed the callback connection without acknowledging".into())
        } else {
            Err(reply.to_owned())
        }
    }
}

#[cfg(not(unix))]
mod ipc {
    use super::*;

    pub struct CallbackListener;

    impl CallbackListener {
        pub fn bind() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "automatic browser callback is currently supported on Unix systems",
            ))
        }

        pub async fn wait_for_callback(&self, _timeout: Duration) -> Result<String, String> {
            Err("automatic browser callback is currently supported on Unix systems".into())
        }
    }

    pub fn send_callback(_callback_url: &str) -> Result<(), String> {
        Err("automatic browser callback is currently supported on Unix systems".into())
    }
}

pub use ipc::{CallbackListener, send_callback};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_desktop_entry_keeps_simple_path_unquoted_and_quotes_special_paths() {
        let simple = format_desktop_entry(Path::new("/home/mi/.cargo/bin/noodle"));
        assert!(simple.contains("Exec=/home/mi/.cargo/bin/noodle auth-callback %u\n"));
        assert!(
            simple.contains("MimeType=x-scheme-handler/noodle;x-scheme-handler/moodlemobile;\n")
        );

        let spaced = format_desktop_entry(Path::new("/tmp/my apps/noodle$bin"));
        assert!(spaced.contains("Exec=\"/tmp/my apps/noodle\\$bin\" auth-callback %u\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn callback_listener_ignores_invalid_payloads_and_accepts_valid_token() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("noodle").join("auth-callback.sock");
        // Pre-create a stale file to confirm bind_at cleans it up.
        fs::create_dir_all(sock_path.parent().unwrap()).unwrap();
        fs::write(&sock_path, b"stale").unwrap();

        let listener = CallbackListener::bind_at(sock_path.clone()).unwrap();
        let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let valid_url = format!("noodle://token={}", STANDARD.encode("sig:::valid_ws_token"));
        let sock_clone = sock_path.clone();
        let expected_url = valid_url.clone();

        let sender = tokio::task::spawn_blocking(move || {
            // Invalid payload directly over UnixStream should be rejected while listener stays alive.
            {
                use std::os::unix::net::UnixStream;
                let mut bad = UnixStream::connect(&sock_clone).unwrap();
                bad.write_all(b"not a valid token url\n").unwrap();
                bad.flush().unwrap();
                let mut reply = String::new();
                BufReader::new(bad).read_line(&mut reply).unwrap();
                assert!(reply.starts_with("ERR:"));
            }

            ipc::send_callback_to(&sock_clone, &expected_url).unwrap();
        });

        let received = listener
            .wait_for_callback(Duration::from_secs(5))
            .await
            .unwrap();
        sender.await.unwrap();
        assert_eq!(received, valid_url);

        drop(listener);
        assert!(!sock_path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn callback_listener_drop_does_not_remove_newer_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("auth-callback.sock");

        let first = CallbackListener::bind_at(sock_path.clone()).unwrap();
        let second = CallbackListener::bind_at(sock_path.clone()).unwrap();

        drop(first);
        assert!(
            sock_path.exists(),
            "dropping old listener must not delete newer socket"
        );

        drop(second);
        assert!(!sock_path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn callback_listener_times_out_when_no_callback_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("auth-callback.sock");
        let listener = CallbackListener::bind_at(sock_path).unwrap();
        let err = listener
            .wait_for_callback(Duration::from_millis(60))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"));
    }

    #[cfg(unix)]
    #[test]
    fn send_callback_to_reports_missing_listener() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("missing.sock");
        let valid_url = format!("noodle://token={}", STANDARD.encode("sig:::tok"));
        let err = ipc::send_callback_to(&sock_path, &valid_url).unwrap_err();
        assert!(err.contains("no active `noodle auth` session"));
    }
}
