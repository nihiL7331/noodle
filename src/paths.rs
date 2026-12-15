use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const APP_NAME: &str = "noodle";

pub fn config_path() -> Option<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config").map(|dir| dir.join(APP_NAME).join("config.json"))
}

pub fn data_dir() -> Option<PathBuf> {
    xdg_dir("XDG_DATA_HOME", ".local/share").map(|dir| dir.join(APP_NAME))
}

pub fn session_path() -> Option<PathBuf> {
    data_dir().map(|dir| dir.join("session.json"))
}

pub fn applications_dir() -> Option<PathBuf> {
    applications_dir_with(
        env_path("XDG_DATA_HOME").as_deref(),
        env_path("HOME").as_deref(),
    )
}

pub fn auth_socket_path() -> Option<PathBuf> {
    auth_socket_path_with(
        env_path("XDG_RUNTIME_DIR").as_deref(),
        env_path("XDG_DATA_HOME").as_deref(),
        env_path("HOME").as_deref(),
    )
}

fn applications_dir_with(xdg_data_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    xdg_data_home
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".local/share")))
        .map(|dir| dir.join("applications"))
}

fn auth_socket_path_with(
    xdg_runtime_dir: Option<&Path>,
    xdg_data_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(runtime_dir) = xdg_runtime_dir {
        return Some(runtime_dir.join(APP_NAME).join("auth-callback.sock"));
    }
    xdg_data_home
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".local/share")))
        .map(|dir| dir.join(APP_NAME).join("auth-callback.sock"))
}

pub fn cache_dir() -> Option<PathBuf> {
    xdg_dir("XDG_CACHE_HOME", ".cache").map(|dir| dir.join(APP_NAME))
}

pub fn default_download_dir() -> Option<PathBuf> {
    if let Some(dir) = env_path("XDG_DOWNLOAD_DIR") {
        return Some(dir.join(APP_NAME));
    }
    env_path("HOME").map(|home| home.join("Downloads").join(APP_NAME))
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = env_path("HOME")
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = env_path("HOME")
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

pub fn write_atomic(path: &Path, bytes: &[u8], secret: bool) -> io::Result<()> {
    let target = match fs::canonicalize(path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(error) => return Err(error),
    };
    let directory = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent directory: {}", target.display()),
        )
    })?;
    fs::create_dir_all(directory)?;

    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = secret;

    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(&target).map_err(|error| error.error)?;
    Ok(())
}

fn xdg_dir(env_key: &str, fallback_subpath: &str) -> Option<PathBuf> {
    if let Some(dir) = env_path(env_key) {
        return Some(dir);
    }
    env_path("HOME").map(|home| home.join(fallback_subpath))
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_tilde_preserves_absolute_paths() {
        assert_eq!(expand_tilde("/tmp/noodle"), PathBuf::from("/tmp/noodle"));
    }

    #[test]
    fn write_atomic_creates_and_overwrites_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("session.json");
        write_atomic(&target, b"first", true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        write_atomic(&target, b"second", true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
    }

    #[test]
    fn applications_dir_uses_xdg_data_home_or_home_fallback() {
        assert_eq!(
            applications_dir_with(Some(Path::new("/custom/data")), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/custom/data/applications"))
        );
        assert_eq!(
            applications_dir_with(None, Some(Path::new("/home/u"))),
            Some(PathBuf::from("/home/u/.local/share/applications"))
        );
        assert_eq!(applications_dir_with(None, None), None);
    }

    #[test]
    fn auth_socket_path_prefers_runtime_dir_then_data_dir() {
        assert_eq!(
            auth_socket_path_with(
                Some(Path::new("/run/user/1000")),
                Some(Path::new("/custom/data")),
                Some(Path::new("/home/u"))
            ),
            Some(PathBuf::from("/run/user/1000/noodle/auth-callback.sock"))
        );
        assert_eq!(
            auth_socket_path_with(
                None,
                Some(Path::new("/custom/data")),
                Some(Path::new("/home/u"))
            ),
            Some(PathBuf::from("/custom/data/noodle/auth-callback.sock"))
        );
        assert_eq!(
            auth_socket_path_with(None, None, Some(Path::new("/home/u"))),
            Some(PathBuf::from(
                "/home/u/.local/share/noodle/auth-callback.sock"
            ))
        );
        assert_eq!(auth_socket_path_with(None, None, None), None);
    }
}
