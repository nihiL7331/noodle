use std::{collections::BTreeMap, fs, io, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    appearance::{Chrome, Theme},
    downloads,
    model::Course,
    paths,
};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_dir: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub course_download_dirs: BTreeMap<u64, String>,
    pub theme: Theme,
    #[serde(default)]
    pub theme_configured: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub course_themes: BTreeMap<u64, Theme>,
}

impl Config {
    pub fn load() -> io::Result<Self> {
        let Some(path) = paths::config_path() else {
            return Ok(Self::default());
        };
        match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} ({error})", path.display()),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let path =
            paths::config_path().ok_or_else(|| io::Error::other("Set XDG_CONFIG_HOME or HOME"))?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        paths::write_atomic(&path, &bytes, false)
    }

    pub fn resolved_download_dir(&self) -> io::Result<PathBuf> {
        if let Some(custom) = &self.download_dir {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return Ok(paths::expand_tilde(trimmed));
            }
        }
        paths::default_download_dir()
            .ok_or_else(|| io::Error::other("Set XDG_DOWNLOAD_DIR or HOME"))
    }

    pub fn display_download_dir(&self) -> String {
        if let Some(custom) = &self.download_dir {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        paths::default_download_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/Downloads/noodle".into())
    }

    pub fn course_download_dir_override(&self, course_id: u64) -> Option<&str> {
        self.course_download_dirs
            .get(&course_id)
            .map(String::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
    }

    pub fn course_download_dir_input(&self, course_id: u64) -> Option<String> {
        self.course_download_dir_override(course_id)
            .map(str::to_owned)
    }

    pub fn display_course_download_dir(&self, course_id: Option<u64>) -> String {
        match course_id {
            Some(id) => self
                .course_download_dir_override(id)
                .map(str::to_owned)
                .unwrap_or_else(|| "Inherit (app default)".to_owned()),
            None => "No course selected".to_owned(),
        }
    }

    pub fn set_course_download_dir(&mut self, course_id: u64, raw: Option<&str>) {
        match raw.map(str::trim).filter(|path| !path.is_empty()) {
            Some(path) => {
                self.course_download_dirs.insert(course_id, path.to_owned());
            }
            None => {
                self.course_download_dirs.remove(&course_id);
            }
        }
    }

    pub fn resolved_course_download_dir(&self, course: &Course) -> io::Result<PathBuf> {
        if let Some(custom) = self.course_download_dir_override(course.id) {
            return Ok(paths::expand_tilde(custom));
        }
        let base = self.resolved_download_dir()?;
        Ok(downloads::course_dir(&base, course))
    }

    pub fn active_theme(&self, course_id: Option<u64>) -> Theme {
        course_id
            .and_then(|id| self.course_themes.get(&id).copied())
            .unwrap_or(self.theme)
    }

    pub fn chrome(&self, course_id: Option<u64>) -> Chrome {
        self.active_theme(course_id).chrome()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn course(id: u64, shortname: &str) -> Course {
        Course {
            id,
            shortname: shortname.into(),
            fullname: "Algorithms".into(),
            summary: String::new(),
            is_favourite: false,
            hidden: false,
            progress: None,
            format: None,
            startdate: None,
            enddate: None,
        }
    }

    #[test]
    fn resolves_default_and_custom_course_download_directories() {
        let mut config = Config::default();
        config.download_dir = Some("/tmp/noodle-base".into());
        let algorithms = course(1, "AiSD");

        assert_eq!(
            config.resolved_course_download_dir(&algorithms).unwrap(),
            PathBuf::from("/tmp/noodle-base/AiSD")
        );

        config.set_course_download_dir(1, Some("/tmp/studies/algorithms"));
        assert_eq!(
            config.resolved_course_download_dir(&algorithms).unwrap(),
            PathBuf::from("/tmp/studies/algorithms")
        );
        assert_eq!(
            config.display_course_download_dir(Some(1)),
            "/tmp/studies/algorithms"
        );

        config.set_course_download_dir(1, Some("   "));
        assert_eq!(
            config.resolved_course_download_dir(&algorithms).unwrap(),
            PathBuf::from("/tmp/noodle-base/AiSD")
        );
        assert_eq!(
            config.display_course_download_dir(Some(1)),
            "Inherit (app default)"
        );
    }
}
