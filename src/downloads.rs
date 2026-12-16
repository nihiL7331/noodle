use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::model::{Course, ModuleFile};

pub fn course_dir(base_dir: &Path, course: &Course) -> PathBuf {
    let course_label = if course.shortname.trim().is_empty() {
        &course.fullname
    } else {
        &course.shortname
    };
    base_dir.join(sanitize_segment(course_label))
}

pub fn target_path_in_dir(course_dir: &Path, section_name: &str, file: &ModuleFile) -> PathBuf {
    let mut path = course_dir.join(sanitize_segment(section_name));

    for segment in file.filepath.split(['/', '\\']) {
        let trimmed = segment.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            continue;
        }
        path.push(sanitize_segment(trimmed));
    }

    path.join(sanitize_segment(&file.filename))
}

pub fn sanitize_segment(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(96));
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        let mapped = if ch.is_control()
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            '_'
        } else {
            ch
        };
        if mapped.is_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
            }
            prev_space = true;
        } else {
            cleaned.push(mapped);
            prev_space = false;
        }
        if cleaned.chars().count() >= 96 {
            break;
        }
    }
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "unnamed".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn is_downloaded(path: &Path, expected_size: u64) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if expected_size > 0 {
        meta.len() == expected_size
    } else {
        meta.len() > 0
    }
}

pub fn is_image_file(file: &ModuleFile) -> bool {
    if let Some(mime) = file.mimetype.as_deref()
        && matches!(
            mime,
            "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
        )
    {
        return true;
    }
    let lower = file.filename.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
}

pub fn is_text_file(file: &ModuleFile) -> bool {
    if let Some(mime) = file.mimetype.as_deref()
        && (mime.starts_with("text/")
            || matches!(
                mime,
                "application/json" | "application/xml" | "application/x-sh"
            ))
    {
        return true;
    }
    let lower = file.filename.to_ascii_lowercase();
    [
        ".txt", ".md", ".typ", ".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".py", ".ml", ".mli",
        ".hs", ".java", ".js", ".ts", ".json", ".toml", ".yaml", ".yml", ".sh", ".csv", ".sql",
        ".tex", ".html", ".htm", ".xml", ".css",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

pub fn open_with_xdg(target: &str) -> io::Result<()> {
    Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_segment_strips_unsafe_path_chars() {
        assert_eq!(
            sanitize_segment("Week 1 / Intro: *PDF*"),
            "Week 1 _ Intro_ _PDF_"
        );
        assert_eq!(sanitize_segment(".."), "unnamed");
        assert_eq!(sanitize_segment("   "), "unnamed");
    }

    #[test]
    fn target_path_builds_structured_download_location() {
        let course = Course {
            id: 1,
            shortname: "AiSD-2026".into(),
            fullname: "Algorithms".into(),
            summary: String::new(),
            is_favourite: false,
            hidden: false,
            progress: None,
            format: None,
            startdate: None,
            enddate: None,
        };
        let file = ModuleFile {
            filename: "karatsuba.rs".into(),
            filepath: "/code/examples/".into(),
            filesize: 123,
            fileurl: String::new(),
            timemodified: None,
            mimetype: Some("text/plain".into()),
        };
        let course_dir = course_dir(Path::new("/tmp/noodle"), &course);
        assert_eq!(course_dir, PathBuf::from("/tmp/noodle/AiSD-2026"));
        let dest = target_path_in_dir(&course_dir, "Week 1", &file);
        assert_eq!(
            dest,
            PathBuf::from("/tmp/noodle/AiSD-2026/Week 1/code/examples/karatsuba.rs")
        );
        let custom = target_path_in_dir(Path::new("/tmp/custom-dir"), "Week 1", &file);
        assert_eq!(
            custom,
            PathBuf::from("/tmp/custom-dir/Week 1/code/examples/karatsuba.rs")
        );
    }

    #[test]
    fn detects_image_and_text_files() {
        let img = ModuleFile {
            filename: "diagram.png".into(),
            filepath: "/".into(),
            filesize: 100,
            fileurl: String::new(),
            timemodified: None,
            mimetype: Some("image/png".into()),
        };
        let code = ModuleFile {
            filename: "solution.rs".into(),
            filepath: "/".into(),
            filesize: 100,
            fileurl: String::new(),
            timemodified: None,
            mimetype: None,
        };
        assert!(is_image_file(&img));
        assert!(!is_text_file(&img));
        assert!(is_text_file(&code));
        assert!(!is_image_file(&code));
    }
}
