use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, de::DeserializeOwned};
use url::Url;

use crate::model::{
    AssignmentDetails, Course, ForumDiscussion, ForumPost, Module, ModuleFile, ModuleKind, Section,
};

const MOBILE_SERVICE: &str = "moodle_mobile_app";
pub const DEFAULT_SSO_URL_SCHEME: &str = "noodle";
const USER_AGENT: &str = concat!("noodle/", env!("CARGO_PKG_VERSION"));

#[derive(Debug)]
pub enum MoodleError {
    InvalidUrl(String),
    InvalidToken(String),
    Http(reqwest::Error),
    Api { errorcode: String, message: String },
    Decode(String),
}

impl fmt::Display for MoodleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid Moodle URL: {msg}"),
            Self::InvalidToken(msg) => write!(f, "invalid token: {msg}"),
            Self::Http(err) => write!(f, "network error: {err}"),
            Self::Api { errorcode, message } => {
                if errorcode.is_empty() {
                    write!(f, "Moodle API error: {message}")
                } else {
                    write!(f, "Moodle API error ({errorcode}): {message}")
                }
            }
            Self::Decode(msg) => write!(f, "unexpected Moodle response: {msg}"),
        }
    }
}

impl std::error::Error for MoodleError {}

impl MoodleError {
    pub fn is_invalid_token(&self) -> bool {
        matches!(
            self,
            Self::Api { errorcode, .. }
                if matches!(errorcode.as_str(), "invalidtoken" | "tokenexpired")
        )
    }

    pub fn user_message(&self) -> String {
        if self.is_invalid_token() {
            "Session expired — run `noodle auth` to sign in again".to_owned()
        } else {
            self.to_string()
        }
    }
}

impl From<reqwest::Error> for MoodleError {
    fn from(value: reqwest::Error) -> Self {
        Self::Http(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedToken {
    pub wstoken: String,
    pub privatetoken: Option<String>,
    pub signature: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SiteInfo {
    pub sitename: String,
    pub username: String,
    pub fullname: String,
    pub userid: u64,
    #[serde(default)]
    pub siteurl: String,
    #[serde(default)]
    pub release: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    token: Option<String>,
    privatetoken: Option<String>,
    error: Option<String>,
    errorcode: Option<String>,
}

#[derive(Clone)]
pub struct MoodleClient {
    base_url: String,
    wstoken: String,
    http: Client,
}

impl MoodleClient {
    pub fn new(
        base_url: impl Into<String>,
        wstoken: impl Into<String>,
    ) -> Result<Self, MoodleError> {
        let base_url = normalize_base_url(&base_url.into())?;
        let http = build_http_client()?;
        Ok(Self {
            base_url,
            wstoken: wstoken.into(),
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn call<T: DeserializeOwned>(
        &self,
        wsfunction: &str,
        params: &[(&str, &str)],
    ) -> Result<T, MoodleError> {
        let endpoint = format!("{}/webservice/rest/server.php", self.base_url);
        let mut form: Vec<(&str, &str)> = Vec::with_capacity(params.len() + 3);
        form.push(("wstoken", &self.wstoken));
        form.push(("wsfunction", wsfunction));
        form.push(("moodlewsrestformat", "json"));
        form.extend_from_slice(params);

        let response = self
            .http
            .post(&endpoint)
            .form(&form)
            .send()
            .await?
            .error_for_status()?;

        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|err| MoodleError::Decode(err.to_string()))?;

        check_api_error(&value)?;

        serde_json::from_value(value).map_err(|err| MoodleError::Decode(err.to_string()))
    }

    pub async fn get_site_info(&self) -> Result<SiteInfo, MoodleError> {
        self.call("core_webservice_get_site_info", &[]).await
    }

    pub async fn get_user_courses(&self, user_id: u64) -> Result<Vec<Course>, MoodleError> {
        let uid = user_id.to_string();
        let raw: Vec<RawCourse> = self
            .call("core_enrol_get_users_courses", &[("userid", &uid)])
            .await?;
        Ok(parse_courses(raw))
    }

    pub async fn get_course_contents(&self, course_id: u64) -> Result<Vec<Section>, MoodleError> {
        let cid = course_id.to_string();
        let raw: Vec<RawSection> = self
            .call("core_course_get_contents", &[("courseid", &cid)])
            .await?;
        Ok(parse_sections(raw))
    }

    fn is_moodle_site_url(&self, url: &Url) -> bool {
        let Ok(base) = Url::parse(&self.base_url) else {
            return false;
        };
        if base.scheme() != url.scheme()
            || base.host_str() != url.host_str()
            || base.port_or_known_default() != url.port_or_known_default()
        {
            return false;
        }
        let base_path = base.path().trim_end_matches('/');
        base_path.is_empty()
            || url.path() == base_path
            || url.path().starts_with(&format!("{base_path}/"))
    }

    pub fn authenticated_url(&self, raw_url: &str) -> Result<String, MoodleError> {
        let mut parsed =
            Url::parse(raw_url).map_err(|err| MoodleError::InvalidUrl(err.to_string()))?;
        let has_token = parsed.query_pairs().any(|(k, _)| k == "token");
        if self.is_moodle_site_url(&parsed) && !has_token {
            parsed.query_pairs_mut().append_pair("token", &self.wstoken);
        }
        Ok(parsed.into())
    }

    pub fn browser_url(&self, raw_url: &str) -> String {
        self.authenticated_url(raw_url)
            .unwrap_or_else(|_| raw_url.to_owned())
    }

    pub async fn download_file(&self, fileurl: &str, dest: &Path) -> Result<PathBuf, MoodleError> {
        let url = self.authenticated_url(fileurl)?;
        let response = self.http.get(&url).send().await?.error_for_status()?;

        let parent = dest.parent().ok_or_else(|| {
            MoodleError::Decode(format!("invalid download destination: {}", dest.display()))
        })?;
        fs::create_dir_all(parent).map_err(|err| MoodleError::Decode(err.to_string()))?;

        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .map_err(|err| MoodleError::Decode(err.to_string()))?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            tmp.write_all(&bytes)
                .map_err(|err| MoodleError::Decode(err.to_string()))?;
        }
        tmp.as_file()
            .sync_all()
            .map_err(|err| MoodleError::Decode(err.to_string()))?;
        tmp.persist(dest)
            .map_err(|err| MoodleError::Decode(err.error.to_string()))?;
        Ok(dest.to_path_buf())
    }

    pub async fn fetch_authenticated_text(&self, fileurl: &str) -> Result<String, MoodleError> {
        let url = self.authenticated_url(fileurl)?;
        let response = self.http.get(&url).send().await?.error_for_status()?;
        response
            .text()
            .await
            .map_err(|err| MoodleError::Decode(err.to_string()))
    }

    pub async fn get_course_pages(
        &self,
        course_id: u64,
    ) -> Result<BTreeMap<u64, String>, MoodleError> {
        let cid = course_id.to_string();
        let raw: PagesResponse = self
            .call("mod_page_get_pages_by_courses", &[("courseids[0]", &cid)])
            .await?;
        let mut pages = BTreeMap::new();
        for page in raw.pages {
            let rendered = strip_html(&page.content);
            pages.insert(page.coursemodule, rendered);
        }
        Ok(pages)
    }

    pub async fn get_forum_discussions(
        &self,
        forum_id: u64,
    ) -> Result<Vec<ForumDiscussion>, MoodleError> {
        let fid = forum_id.to_string();
        let raw: ForumDiscussionsResponse = match self
            .call("mod_forum_get_forum_discussions", &[("forumid", &fid)])
            .await
        {
            Ok(resp) => resp,
            Err(_) => {
                self.call(
                    "mod_forum_get_forum_discussions_paginated",
                    &[("forumid", &fid)],
                )
                .await?
            }
        };
        Ok(parse_forum_discussions(raw.discussions))
    }

    pub async fn get_discussion_posts(
        &self,
        discussion_id: u64,
    ) -> Result<Vec<ForumPost>, MoodleError> {
        let did = discussion_id.to_string();
        let raw: ForumPostsResponse = match self
            .call("mod_forum_get_discussion_posts", &[("discussionid", &did)])
            .await
        {
            Ok(resp) => resp,
            Err(_) => {
                self.call(
                    "mod_forum_get_forum_discussion_posts",
                    &[("discussionid", &did)],
                )
                .await?
            }
        };
        Ok(parse_forum_posts(raw.posts))
    }

    pub async fn get_assignment_details(
        &self,
        course_id: u64,
        cmid: u64,
        instance_id: Option<u64>,
    ) -> Result<AssignmentDetails, MoodleError> {
        let cid = course_id.to_string();
        let resp: AssignCoursesResponse = self
            .call("mod_assign_get_assignments", &[("courseids[0]", &cid)])
            .await?;

        let raw_assign = resp
            .courses
            .into_iter()
            .flat_map(|c| c.assignments)
            .find(|a| a.cmid == cmid || instance_id.is_some_and(|inst| a.id == inst))
            .ok_or_else(|| MoodleError::Decode("assignment not found in Moodle response".into()))?;

        let assign_id = raw_assign.id;
        let aid = assign_id.to_string();
        let status: Option<AssignStatusResponse> = self
            .call("mod_assign_get_submission_status", &[("assignid", &aid)])
            .await
            .ok();

        Ok(parse_assignment_details(raw_assign, status))
    }

    pub async fn get_courses_assignments(
        &self,
        course_ids: &[u64],
    ) -> Result<Vec<(u64, AssignmentDetails)>, MoodleError> {
        if course_ids.is_empty() {
            return Ok(Vec::new());
        }
        let owned_params: Vec<(String, String)> = course_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (format!("courseids[{i}]"), id.to_string()))
            .collect();
        let params: Vec<(&str, &str)> = owned_params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let resp: AssignCoursesResponse = self.call("mod_assign_get_assignments", &params).await?;
        let mut results = Vec::new();
        for course in resp.courses {
            for assign in course.assignments {
                results.push((course.id, parse_assignment_details(assign, None)));
            }
        }
        Ok(results)
    }
}

#[derive(Debug, Deserialize)]
struct PagesResponse {
    #[serde(default)]
    pages: Vec<RawPage>,
}

#[derive(Debug, Deserialize)]
struct RawPage {
    coursemodule: u64,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct ForumDiscussionsResponse {
    #[serde(default)]
    discussions: Vec<RawDiscussion>,
}

#[derive(Debug, Deserialize)]
struct RawDiscussion {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    discussion: Option<u64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    userfullname: Option<String>,
    #[serde(default)]
    timemodified: Option<i64>,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    numreplies: Option<serde_json::Value>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    attachments: Option<Vec<RawAttachment>>,
}

#[derive(Debug, Deserialize)]
struct ForumPostsResponse {
    #[serde(default)]
    posts: Vec<RawPost>,
}

#[derive(Debug, Deserialize)]
struct RawPost {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default)]
    userfullname: Option<String>,
    #[serde(default)]
    timecreated: Option<i64>,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    attachments: Option<Vec<RawAttachment>>,
}

#[derive(Debug, Deserialize)]
struct RawAuthor {
    #[serde(default)]
    fullname: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAttachment {
    #[serde(default)]
    filename: String,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    filesize: Option<u64>,
    #[serde(default)]
    fileurl: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    timemodified: Option<i64>,
    #[serde(default)]
    mimetype: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AssignCoursesResponse {
    #[serde(default)]
    courses: Vec<RawAssignCourse>,
}

#[derive(Debug, Deserialize)]
struct RawAssignCourse {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    assignments: Vec<RawAssignment>,
}

#[derive(Debug, Deserialize)]
struct RawAssignment {
    id: u64,
    #[serde(default)]
    cmid: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    intro: Option<String>,
    #[serde(default)]
    duedate: Option<i64>,
    #[serde(default)]
    cutoffdate: Option<i64>,
    #[serde(default)]
    introattachments: Option<Vec<RawAttachment>>,
}

#[derive(Debug, Deserialize)]
struct AssignStatusResponse {
    #[serde(default)]
    lastattempt: Option<RawLastAttempt>,
    #[serde(default)]
    feedback: Option<RawAssignFeedback>,
}

#[derive(Debug, Deserialize)]
struct RawLastAttempt {
    #[serde(default)]
    submission: Option<RawSubmission>,
    #[serde(default)]
    gradingstatus: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawSubmission {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    plugins: Option<Vec<RawSubmissionPlugin>>,
}

#[derive(Debug, Deserialize)]
struct RawSubmissionPlugin {
    #[serde(default)]
    fileareas: Option<Vec<RawFileArea>>,
}

#[derive(Debug, Deserialize)]
struct RawFileArea {
    #[serde(default)]
    files: Option<Vec<RawAttachment>>,
}

#[derive(Debug, Deserialize)]
struct RawAssignFeedback {
    #[serde(default)]
    gradefordisplay: Option<String>,
}

fn parse_attachments(raw: Option<Vec<RawAttachment>>) -> Vec<ModuleFile> {
    raw.unwrap_or_default()
        .into_iter()
        .filter(|a| !a.filename.is_empty())
        .map(|a| ModuleFile {
            filename: a.filename,
            filepath: a.filepath.unwrap_or_else(|| "/".into()),
            filesize: a.filesize.unwrap_or(0),
            fileurl: a.fileurl.or(a.url).unwrap_or_default(),
            timemodified: a.timemodified,
            mimetype: a.mimetype,
        })
        .collect()
}

fn parse_forum_discussions(raw: Vec<RawDiscussion>) -> Vec<ForumDiscussion> {
    let mut discussions: Vec<ForumDiscussion> = raw
        .into_iter()
        .map(|d| {
            let num_replies = match d.numreplies {
                Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0) as u32,
                Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
                _ => 0,
            };
            let subject = d.subject.filter(|s| !s.trim().is_empty()).unwrap_or(d.name);
            ForumDiscussion {
                id: d.discussion.unwrap_or(d.id),
                subject: decode_html_entities(subject.trim()),
                author: d
                    .userfullname
                    .map(|a| decode_html_entities(a.trim()))
                    .unwrap_or_else(|| "Unknown".into()),
                modified: d.timemodified.or(d.created).unwrap_or(0),
                num_replies,
                pinned: d.pinned.unwrap_or(false),
                message: strip_html(d.message.as_deref().unwrap_or_default()),
                attachments: parse_attachments(d.attachments),
            }
        })
        .collect();
    discussions.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.modified.cmp(&a.modified))
    });
    discussions
}

fn parse_forum_posts(raw: Vec<RawPost>) -> Vec<ForumPost> {
    let mut posts: Vec<ForumPost> = raw
        .into_iter()
        .map(|p| {
            let author = p
                .author
                .and_then(|a| a.fullname)
                .or(p.userfullname)
                .map(|a| decode_html_entities(a.trim()))
                .unwrap_or_else(|| "Unknown".into());
            ForumPost {
                id: p.id,
                subject: decode_html_entities(p.subject.trim()),
                author,
                created: p.timecreated.or(p.created).unwrap_or(0),
                message: strip_html(p.message.as_deref().unwrap_or_default()),
                attachments: parse_attachments(p.attachments),
            }
        })
        .collect();
    posts.sort_by_key(|p| p.created);
    posts
}

fn parse_assignment_details(
    assign: RawAssignment,
    status: Option<AssignStatusResponse>,
) -> AssignmentDetails {
    let due_date = assign.duedate.filter(|d| *d > 0);
    let cutoff_date = assign.cutoffdate.filter(|d| *d > 0);
    let intro_attachments = parse_attachments(assign.introattachments);

    let mut submission_status = None;
    let mut grading_status = None;
    let mut grade = None;
    let mut submission_files = Vec::new();

    if let Some(st) = status {
        if let Some(last) = st.lastattempt {
            grading_status = last.gradingstatus.filter(|s| !s.is_empty());
            if let Some(sub) = last.submission {
                submission_status = sub.status.filter(|s| !s.is_empty());
                for plugin in sub.plugins.unwrap_or_default() {
                    for area in plugin.fileareas.unwrap_or_default() {
                        submission_files.extend(parse_attachments(area.files));
                    }
                }
            }
        }
        if let Some(fb) = st.feedback {
            grade = fb
                .gradefordisplay
                .map(|g| strip_html(&g))
                .filter(|g| !g.is_empty());
        }
    }

    AssignmentDetails {
        id: assign.id,
        cmid: assign.cmid,
        name: decode_html_entities(assign.name.trim()),
        intro: strip_html(assign.intro.as_deref().unwrap_or_default()),
        due_date,
        cutoff_date,
        submission_status,
        grading_status,
        grade,
        intro_attachments,
        submission_files,
    }
}

#[derive(Debug, Deserialize)]
struct RawCourse {
    id: u64,
    #[serde(default)]
    shortname: String,
    #[serde(default)]
    fullname: String,
    #[serde(default)]
    displayname: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    isfavourite: Option<bool>,
    #[serde(default)]
    hidden: Option<bool>,
    #[serde(default)]
    progress: Option<f64>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    startdate: Option<i64>,
    #[serde(default)]
    enddate: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RawSection {
    id: u64,
    #[serde(default)]
    section: Option<u32>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    visible: Option<u8>,
    #[serde(default)]
    modules: Vec<RawModule>,
}

#[derive(Debug, Deserialize)]
struct RawModule {
    id: u64,
    #[serde(default)]
    instance: Option<u64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    modname: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    uservisible: Option<bool>,
    #[serde(default)]
    contents: Option<Vec<RawContent>>,
}

#[derive(Debug, Deserialize)]
struct RawContent {
    #[serde(rename = "type", default)]
    content_type: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    filepath: Option<String>,
    #[serde(default)]
    filesize: Option<u64>,
    #[serde(default)]
    fileurl: Option<String>,
    #[serde(default)]
    timemodified: Option<i64>,
    #[serde(default)]
    mimetype: Option<String>,
}

fn parse_courses(raw: Vec<RawCourse>) -> Vec<Course> {
    let mut courses: Vec<Course> = raw
        .into_iter()
        .map(|c| {
            let fullname = c
                .displayname
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(c.fullname);
            Course {
                id: c.id,
                shortname: decode_html_entities(&c.shortname),
                fullname: decode_html_entities(&fullname),
                summary: strip_html(c.summary.as_deref().unwrap_or_default()),
                is_favourite: c.isfavourite.unwrap_or(false),
                hidden: c.hidden.unwrap_or(false),
                progress: c.progress,
                format: c.format,
                startdate: c.startdate,
                enddate: c.enddate,
            }
        })
        .collect();

    courses.sort_by(|a, b| {
        b.is_favourite
            .cmp(&a.is_favourite)
            .then_with(|| a.fullname.to_lowercase().cmp(&b.fullname.to_lowercase()))
    });
    courses
}

fn parse_sections(raw: Vec<RawSection>) -> Vec<Section> {
    raw.into_iter()
        .filter_map(|s| {
            let summary = strip_html(s.summary.as_deref().unwrap_or_default());
            let modules: Vec<Module> = s
                .modules
                .into_iter()
                .filter(|m| m.uservisible.unwrap_or(true))
                .map(parse_module)
                .collect();

            // Skip hidden/empty placeholder sections.
            if s.visible == Some(0) && modules.is_empty() {
                return None;
            }
            if modules.is_empty() && summary.is_empty() {
                return None;
            }

            let name = decode_html_entities(s.name.trim());
            let name = if name.is_empty() {
                format!("Section {}", s.section.unwrap_or(0))
            } else {
                name
            };

            Some(Section {
                id: s.id,
                section_num: s.section.unwrap_or(0),
                name,
                summary,
                modules,
            })
        })
        .collect()
}

fn parse_module(m: RawModule) -> Module {
    let kind = ModuleKind::from_modname(&m.modname);
    let mut external_url: Option<String> = None;
    let mut files = Vec::new();

    for item in m.contents.unwrap_or_default() {
        let content_type = item.content_type.as_deref().unwrap_or("file");
        if content_type == "url" {
            if external_url.is_none() {
                external_url = item.fileurl.filter(|u| !u.is_empty());
            }
            continue;
        }
        if content_type == "file"
            && let Some(filename) = item.filename.filter(|f| !f.is_empty())
        {
            files.push(ModuleFile {
                filename,
                filepath: item.filepath.unwrap_or_else(|| "/".into()),
                filesize: item.filesize.unwrap_or(0),
                fileurl: item.fileurl.unwrap_or_default(),
                timemodified: item.timemodified,
                mimetype: item.mimetype,
            });
        }
    }

    let description = m
        .description
        .as_deref()
        .map(strip_html)
        .filter(|text| !text.is_empty());

    let url = if kind == ModuleKind::Url {
        external_url.or(m.url)
    } else {
        m.url
    };

    let name = decode_html_entities(m.name.trim());
    let name = if name.is_empty() && kind == ModuleKind::Label {
        description
            .as_deref()
            .and_then(|d| d.lines().next())
            .unwrap_or("Note")
            .to_owned()
    } else {
        name
    };

    Module {
        id: m.id,
        instance: m.instance,
        name,
        kind,
        description,
        url,
        contents: files,
        page_content: None,
    }
}

pub fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    let mut active_href: Option<String> = None;
    let mut active_link_text = String::new();

    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag_buf.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let tag = tag_buf
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                match tag.as_str() {
                    "a" => {
                        if let Some(href) = extract_href(&tag_buf) {
                            active_href = Some(href);
                            active_link_text.clear();
                        }
                    }
                    "/a" => {
                        if let Some(href) = active_href.take() {
                            let label = decode_html_entities(active_link_text.trim());
                            if !active_link_text.is_empty() && out.ends_with(&active_link_text) {
                                let new_len = out.len() - active_link_text.len();
                                out.truncate(new_len);
                            }
                            if label.is_empty()
                                || label.trim_end_matches('/') == href.trim_end_matches('/')
                            {
                                out.push_str(&href);
                            } else {
                                let safe_label = label.replace(['[', ']'], "");
                                out.push_str(&format!("[{safe_label}]({href})"));
                            }
                            active_link_text.clear();
                        }
                    }
                    "br" | "br/" | "/p" | "/div" | "/li" | "/h1" | "/h2" | "/h3" | "/h4"
                    | "/tr" => {
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    "li" => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("• ");
                    }
                    _ => {}
                }
            }
            _ if in_tag => tag_buf.push(ch),
            _ => {
                out.push(ch);
                if active_href.is_some() {
                    active_link_text.push(ch);
                }
            }
        }
    }

    let decoded = decode_html_entities(&out);
    let mut cleaned_lines: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for line in decoded.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_blank && !cleaned_lines.is_empty() {
                cleaned_lines.push(String::new());
            }
            prev_blank = true;
        } else {
            cleaned_lines.push(trimmed.to_owned());
            prev_blank = false;
        }
    }
    while cleaned_lines.last().is_some_and(String::is_empty) {
        cleaned_lines.pop();
    }
    cleaned_lines.join("\n")
}

fn extract_href(tag_buf: &str) -> Option<String> {
    let lower = tag_buf.to_ascii_lowercase();
    let idx = lower.find("href=")?;
    let rest = tag_buf[idx + 5..].trim_start();
    let raw = if let Some(after_quote) = rest.strip_prefix('"') {
        after_quote.split('"').next()?
    } else if let Some(after_quote) = rest.strip_prefix('\'') {
        after_quote.split('\'').next()?
    } else {
        rest.split_whitespace().next()?
    };
    let decoded = decode_html_entities(raw.trim());
    if decoded.starts_with("http://") || decoded.starts_with("https://") {
        Some(decoded)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextLink {
    pub label: String,
    pub url: String,
}

const FILE_EXTENSIONS: &[&str] = &[
    "pdf", "doc", "docx", "ppt", "pptx", "xls", "xlsx", "odt", "ods", "odp", "rtf", "zip", "tar",
    "gz", "tgz", "bz2", "xz", "7z", "rar", "txt", "md", "csv", "tsv", "json", "xml", "yaml", "yml",
    "toml", "typ", "tex", "rst", "ipynb", "rs", "c", "h", "cc", "cpp", "hpp", "py", "ml", "mli",
    "hs", "java", "js", "ts", "tsx", "jsx", "sh", "sql", "css", "png", "jpg", "jpeg", "gif",
    "webp", "svg", "bmp", "ico", "mp3", "wav", "ogg", "flac", "m4a", "mp4", "mov", "avi", "mkv",
    "webm", "epub", "mobi",
];

pub fn is_file_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    if path.contains("pluginfile.php") || path.contains("draftfile.php") {
        return true;
    }
    if parsed.query_pairs().any(|(key, value)| {
        key.eq_ignore_ascii_case("forcedownload")
            && (value == "1" || value.eq_ignore_ascii_case("true"))
    }) {
        return true;
    }
    let Some(filename) = path.rsplit('/').find(|segment| !segment.is_empty()) else {
        return false;
    };
    let Some((_, extension)) = filename.rsplit_once('.') else {
        return false;
    };
    FILE_EXTENSIONS.contains(&extension)
}

pub fn filename_from_url(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return "download".to_owned();
    };
    let mut candidate = parsed
        .path_segments()
        .and_then(|segments| segments.filter(|s| !s.is_empty()).next_back())
        .map(percent_decode)
        .unwrap_or_default();
    let lower = candidate.to_ascii_lowercase();
    if candidate.is_empty()
        || matches!(
            lower.as_str(),
            "pluginfile.php" | "draftfile.php" | "tokenpluginfile.php" | "view.php"
        )
    {
        if let Some(from_query) = parsed.query_pairs().find_map(|(key, value)| {
            let key = key.to_ascii_lowercase();
            (key == "file" || key == "filename").then(|| value.into_owned())
        }) && let Some(name) = from_query.rsplit(['/', '\\']).find(|s| !s.is_empty())
        {
            candidate = name.to_owned();
        }
    }
    if matches!(
        candidate.to_ascii_lowercase().as_str(),
        "pluginfile.php" | "draftfile.php" | "tokenpluginfile.php" | "view.php"
    ) {
        candidate.clear();
    }
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "download".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn extract_links(text: &str) -> Vec<TextLink> {
    let mut links: Vec<TextLink> = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        if let Some(open_bracket) = rest.find('[')
            && let Some(close_bracket_rel) = rest[open_bracket + 1..].find("](")
        {
            let close_bracket = open_bracket + 1 + close_bracket_rel;
            let after_paren = &rest[close_bracket + 2..];
            if (after_paren.starts_with("https://") || after_paren.starts_with("http://"))
                && let Some(close_paren) = after_paren.find(')')
            {
                collect_bare_links(&rest[..open_bracket], &mut links);
                let label = rest[open_bracket + 1..close_bracket].trim().to_owned();
                let url = after_paren[..close_paren].trim().to_owned();
                if !url.is_empty() && !links.iter().any(|l| l.url == url) {
                    links.push(TextLink {
                        label: if label.is_empty() { url.clone() } else { label },
                        url,
                    });
                }
                rest = &after_paren[close_paren + 1..];
                continue;
            }
            collect_bare_links(&rest[..=open_bracket], &mut links);
            rest = &rest[open_bracket + 1..];
            continue;
        }
        collect_bare_links(rest, &mut links);
        break;
    }

    links
}

fn collect_bare_links(text: &str, links: &mut Vec<TextLink>) {
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(['(', ')', '[', ']', '<', '>', '"', '\'', ',', ';']);
        let candidate = if let Some(idx) = trimmed.find("https://") {
            &trimmed[idx..]
        } else if let Some(idx) = trimmed.find("http://") {
            &trimmed[idx..]
        } else {
            continue;
        };
        let cleaned = candidate.trim_end_matches(['.', ',', ';', ':', ')', ']', '>', '"', '\'']);
        if cleaned.len() > "https://".len() && !links.iter().any(|l| l.url == cleaned) {
            links.push(TextLink {
                label: cleaned.to_owned(),
                url: cleaned.to_owned(),
            });
        }
    }
}

fn decode_html_entities(input: &str) -> String {
    input
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
}

pub async fn login_with_password(
    base_url: &str,
    username: &str,
    password: &str,
) -> Result<ParsedToken, MoodleError> {
    let base_url = normalize_base_url(base_url)?;
    let http = build_http_client()?;
    let endpoint = format!("{base_url}/login/token.php");

    let response = http
        .post(&endpoint)
        .form(&[
            ("username", username),
            ("password", password),
            ("service", MOBILE_SERVICE),
        ])
        .send()
        .await?
        .error_for_status()?;

    let payload: TokenEndpointResponse = response
        .json()
        .await
        .map_err(|err| MoodleError::Decode(err.to_string()))?;

    if let Some(error) = payload.error {
        return Err(MoodleError::Api {
            errorcode: payload.errorcode.unwrap_or_default(),
            message: error,
        });
    }

    let wstoken = payload
        .token
        .filter(|token| !token.is_empty())
        .ok_or_else(|| MoodleError::Decode("login/token.php did not return a token".into()))?;

    Ok(ParsedToken {
        wstoken,
        privatetoken: payload.privatetoken.filter(|token| !token.is_empty()),
        signature: None,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct IdentityProvider {
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PublicSiteConfig {
    pub wwwroot: String,
    pub httpswwwroot: String,
    pub sitename: String,
    pub typeoflogin: Option<u8>,
    pub launchurl: Option<String>,
    pub enablewebservices: Option<u8>,
    pub enablemobilewebservice: Option<u8>,
    pub identityproviders: Vec<IdentityProvider>,
}

impl PublicSiteConfig {
    pub fn canonical_base_url(&self) -> Option<String> {
        let candidate = if !self.httpswwwroot.trim().is_empty() {
            &self.httpswwwroot
        } else {
            &self.wwwroot
        };
        normalize_base_url(candidate).ok()
    }

    pub fn prefers_password_login(&self) -> bool {
        self.typeoflogin == Some(1) && self.identityproviders.is_empty()
    }

    pub fn mobile_webservices_disabled(&self) -> bool {
        self.enablewebservices == Some(0) || self.enablemobilewebservice == Some(0)
    }
}

pub async fn fetch_public_config(base_url: &str) -> Result<PublicSiteConfig, MoodleError> {
    let base_url = normalize_base_url(base_url)?;
    let http = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(MoodleError::Http)?;
    let endpoint = format!("{base_url}/lib/ajax/service.php");
    let body = serde_json::json!([{
        "index": 0,
        "methodname": "tool_mobile_get_public_config",
        "args": {}
    }]);

    let response = http
        .post(&endpoint)
        .json(&body)
        .send()
        .await?
        .error_for_status()?;

    let value: serde_json::Value = response
        .json()
        .await
        .map_err(|err| MoodleError::Decode(err.to_string()))?;

    parse_public_config_response(&value)
}

fn parse_public_config_response(
    value: &serde_json::Value,
) -> Result<PublicSiteConfig, MoodleError> {
    let item = value
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| MoodleError::Decode("expected JSON array from service.php".into()))?;

    if item.get("error").and_then(|v| v.as_bool()) == Some(true) {
        let exception = item.get("exception").and_then(|v| v.as_object());
        let errorcode = exception
            .and_then(|obj| obj.get("errorcode"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let message = exception
            .and_then(|obj| obj.get("message"))
            .and_then(|v| v.as_str())
            .or_else(|| item.get("message").and_then(|v| v.as_str()))
            .unwrap_or("failed to fetch Moodle public config")
            .to_owned();
        return Err(MoodleError::Api { errorcode, message });
    }

    let data = item.get("data").ok_or_else(|| {
        MoodleError::Decode("missing data field in public config response".into())
    })?;
    serde_json::from_value(data.clone()).map_err(|err| MoodleError::Decode(err.to_string()))
}

pub fn normalize_base_url(raw: &str) -> Result<String, MoodleError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MoodleError::InvalidUrl("URL cannot be empty".into()));
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let mut parsed =
        Url::parse(&with_scheme).map_err(|err| MoodleError::InvalidUrl(err.to_string()))?;

    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(MoodleError::InvalidUrl(format!(
                "unsupported scheme '{scheme}'"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(MoodleError::InvalidUrl("missing host".into()));
    }

    parsed.set_query(None);
    parsed.set_fragment(None);
    let cleaned = parsed.to_string();
    Ok(cleaned.trim_end_matches('/').to_owned())
}

pub fn generate_passport() -> String {
    #[cfg(unix)]
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        let mut bytes = [0u8; 16];
        if file.read_exact(&mut bytes).is_ok() {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                use fmt::Write as _;
                let _ = write!(&mut hex, "{byte:02x}");
            }
            return hex;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    format!("{nanos}{pid}")
}

fn is_valid_urlscheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

pub fn build_sso_launch_url_with_options(
    base_url: &str,
    launch_url: Option<&str>,
    passport: &str,
    urlscheme: &str,
) -> Result<String, MoodleError> {
    if !is_valid_urlscheme(urlscheme) {
        return Err(MoodleError::InvalidUrl(format!(
            "invalid urlscheme '{urlscheme}'"
        )));
    }

    let mut url = if let Some(raw_launch) = launch_url.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed =
            Url::parse(raw_launch).map_err(|err| MoodleError::InvalidUrl(err.to_string()))?;
        match parsed.scheme() {
            "http" | "https" if parsed.host_str().is_some() => parsed,
            _ => {
                return Err(MoodleError::InvalidUrl(format!(
                    "invalid launch URL '{raw_launch}'"
                )));
            }
        }
    } else {
        let base_url = normalize_base_url(base_url)?;
        Url::parse(&format!("{base_url}/admin/tool/mobile/launch.php"))
            .map_err(|err| MoodleError::InvalidUrl(err.to_string()))?
    };

    url.query_pairs_mut()
        .append_pair("service", MOBILE_SERVICE)
        .append_pair("passport", passport)
        .append_pair("urlscheme", urlscheme);
    Ok(url.into())
}

#[cfg(test)]
pub fn build_sso_launch_url(base_url: &str, passport: &str) -> Result<String, MoodleError> {
    build_sso_launch_url_with_options(base_url, None, passport, DEFAULT_SSO_URL_SCHEME)
}

pub fn parse_token_input(raw: &str) -> Result<ParsedToken, MoodleError> {
    let trimmed = raw.trim().trim_matches(|ch| ch == '"' || ch == '\'');
    if trimmed.is_empty() {
        return Err(MoodleError::InvalidToken("input is empty".into()));
    }

    if let Some(encoded) = extract_mobile_token_payload(trimmed) {
        return decode_mobile_token_payload(&encoded).or_else(|err| {
            let without_trailing = encoded.trim_end_matches('/');
            if without_trailing.len() < encoded.len() {
                decode_mobile_token_payload(without_trailing)
            } else {
                Err(err)
            }
        });
    }

    // If the user pasted just the base64 payload directly, try decoding it as signature:::wstoken.
    if let Ok(parsed) = decode_mobile_token_payload(trimmed) {
        return Ok(parsed);
    }

    // Otherwise accept a raw wstoken (typically 32-char hex string) as long as it has no whitespace.
    if !trimmed.chars().any(char::is_whitespace) && !trimmed.contains("://") {
        return Ok(ParsedToken {
            wstoken: trimmed.to_owned(),
            privatetoken: None,
            signature: None,
        });
    }

    Err(MoodleError::InvalidToken(
        "expected a noodle://token=... or moodlemobile://token=... URL, or a raw wstoken".into(),
    ))
}

fn extract_mobile_token_payload(input: &str) -> Option<String> {
    let (_, after_prefix) = input.split_once("token=")?;
    let token_part = after_prefix
        .split(['&', '#', ' '])
        .next()
        .unwrap_or_default();
    if token_part.is_empty() {
        return None;
    }
    Some(percent_decode(token_part))
}

fn decode_mobile_token_payload(encoded: &str) -> Result<ParsedToken, MoodleError> {
    let decoded_bytes = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .or_else(|_| URL_SAFE.decode(encoded))
        .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
        .map_err(|_| MoodleError::InvalidToken("could not base64-decode mobile token".into()))?;

    let decoded = String::from_utf8(decoded_bytes)
        .map_err(|_| MoodleError::InvalidToken("decoded mobile token is not valid UTF-8".into()))?;

    let parts: Vec<&str> = decoded.split(":::").collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(MoodleError::InvalidToken(
            "decoded mobile token does not match signature:::wstoken format".into(),
        ));
    }

    let signature = parts[0].trim();
    let wstoken = parts[1].trim();
    if wstoken.is_empty() {
        return Err(MoodleError::InvalidToken("decoded wstoken is empty".into()));
    }
    let privatetoken = parts
        .get(2)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    Ok(ParsedToken {
        wstoken: wstoken.to_owned(),
        privatetoken,
        signature: (!signature.is_empty()).then(|| signature.to_owned()),
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn check_api_error(value: &serde_json::Value) -> Result<(), MoodleError> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if object.contains_key("exception") || object.contains_key("errorcode") {
        let errorcode = object
            .get("errorcode")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let message = object
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| object.get("exception").and_then(|v| v.as_str()))
            .unwrap_or("unknown error")
            .to_owned();
        return Err(MoodleError::Api { errorcode, message });
    }
    Ok(())
}

fn build_http_client() -> Result<Client, MoodleError> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(MoodleError::Http)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_url_handles_bare_hosts_and_trailing_slashes() {
        assert_eq!(
            normalize_base_url("skos.ii.uni.wroc.pl/").unwrap(),
            "https://skos.ii.uni.wroc.pl"
        );
        assert_eq!(
            normalize_base_url("https://example.edu/moodle/?foo=bar#top").unwrap(),
            "https://example.edu/moodle"
        );
        assert!(normalize_base_url("ftp://example.edu").is_err());
        assert!(normalize_base_url("   ").is_err());
    }

    #[test]
    fn authenticated_url_adds_token_only_for_same_moodle_site() {
        let client = MoodleClient::new("https://moodle.example.edu", "secret").unwrap();
        assert_eq!(
            client
                .authenticated_url(
                    "https://moodle.example.edu/webservice/pluginfile.php/1/mod_page/content/0/a.pdf"
                )
                .unwrap(),
            "https://moodle.example.edu/webservice/pluginfile.php/1/mod_page/content/0/a.pdf?token=secret"
        );
        assert_eq!(
            client
                .authenticated_url("https://moodle.example.edu/a.pdf?token=existing")
                .unwrap(),
            "https://moodle.example.edu/a.pdf?token=existing"
        );
        assert_eq!(
            client
                .authenticated_url("https://other.example.edu/a.pdf")
                .unwrap(),
            "https://other.example.edu/a.pdf"
        );
        assert_eq!(
            client
                .authenticated_url("https://moodle.example.edu.evil.test/a.pdf")
                .unwrap(),
            "https://moodle.example.edu.evil.test/a.pdf"
        );
    }

    #[test]
    fn detects_file_links_and_extracts_filename() {
        assert!(is_file_url(
            "https://moodle.local/webservice/pluginfile.php/1/mod_page/content/0/slides.pdf?token=x"
        ));
        assert!(is_file_url(
            "https://moodle.local/pluginfile.php/1/mod_forum/attachment/1/notes"
        ));
        assert!(is_file_url("https://example.edu/files/archive.zip"));
        assert!(!is_file_url("https://example.edu/slides?a=1&b=2"));
        assert!(!is_file_url("https://example.edu/page.html"));

        assert_eq!(
            filename_from_url(
                "https://moodle.local/webservice/pluginfile.php/1/mod_page/content/0/Lecture%201.pdf?token=x"
            ),
            "Lecture 1.pdf"
        );
        assert_eq!(
            filename_from_url(
                "https://moodle.local/webservice/pluginfile.php?file=%2F1%2Fmod_page%2Fcontent%2F0%2Fslides.pdf&token=x"
            ),
            "slides.pdf"
        );
        assert_eq!(
            filename_from_url("https://example.edu/download"),
            "download"
        );
    }

    #[test]
    fn parse_token_input_decodes_two_and_three_part_mobile_urls() {
        let two_part = STANDARD.encode("sig123:::wstoken_abc");
        let parsed = parse_token_input(&format!("moodlemobile://token={two_part}")).unwrap();
        assert_eq!(
            parsed,
            ParsedToken {
                wstoken: "wstoken_abc".into(),
                privatetoken: None,
                signature: Some("sig123".into()),
            }
        );

        let three_part = STANDARD.encode("sig123:::wstoken_abc:::priv_xyz");
        let parsed = parse_token_input(&format!("moodlemobile://token={three_part}")).unwrap();
        assert_eq!(
            parsed,
            ParsedToken {
                wstoken: "wstoken_abc".into(),
                privatetoken: Some("priv_xyz".into()),
                signature: Some("sig123".into()),
            }
        );
    }

    #[test]
    fn parse_token_input_handles_percent_encoding_and_raw_tokens() {
        let encoded = STANDARD.encode("sig:::tok123").replace('=', "%3D");
        let parsed = parse_token_input(&format!("moodlemobile://token={encoded}")).unwrap();
        assert_eq!(parsed.wstoken, "tok123");

        let noodle_parsed = parse_token_input(&format!("noodle://token={encoded}")).unwrap();
        assert_eq!(noodle_parsed.wstoken, "tok123");

        // Browser-normalized authority URLs may append a trailing slash.
        let with_slash = parse_token_input(&format!("noodle://token={encoded}/")).unwrap();
        assert_eq!(with_slash.wstoken, "tok123");

        // Base64 containing '/' in the middle (`???` encodes to `Pz8/`).
        let with_inner_slash = STANDARD.encode("???:::tok_slash");
        assert!(with_inner_slash.contains('/'));
        let inner_slash_parsed =
            parse_token_input(&format!("noodle://token={with_inner_slash}/")).unwrap();
        assert_eq!(inner_slash_parsed.wstoken, "tok_slash");

        let raw = parse_token_input("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(raw.wstoken, "0123456789abcdef0123456789abcdef");
        assert_eq!(raw.privatetoken, None);
    }

    #[test]
    fn build_sso_launch_url_formats_query() {
        let url = build_sso_launch_url("skos.ii.uni.wroc.pl", "42").unwrap();
        assert_eq!(
            url,
            "https://skos.ii.uni.wroc.pl/admin/tool/mobile/launch.php?service=moodle_mobile_app&passport=42&urlscheme=noodle"
        );
    }

    #[test]
    fn build_sso_launch_url_with_options_supports_custom_launch_and_validates_scheme() {
        let custom = build_sso_launch_url_with_options(
            "skos.ii.uni.wroc.pl",
            Some("https://skos.ii.uni.wroc.pl/custom/launch.php"),
            "abc",
            "moodlemobile",
        )
        .unwrap();
        assert_eq!(
            custom,
            "https://skos.ii.uni.wroc.pl/custom/launch.php?service=moodle_mobile_app&passport=abc&urlscheme=moodlemobile"
        );

        assert!(
            build_sso_launch_url_with_options("skos.ii.uni.wroc.pl", None, "abc", "123bad")
                .is_err()
        );
        assert!(
            build_sso_launch_url_with_options("skos.ii.uni.wroc.pl", None, "abc", "bad_scheme")
                .is_err()
        );
    }

    #[test]
    fn parse_public_config_response_handles_sso_password_disabled_and_errors() {
        let sso_json = serde_json::json!([{
            "error": false,
            "data": {
                "wwwroot": "https://skos.ii.uni.wroc.pl",
                "httpswwwroot": "https://skos.ii.uni.wroc.pl",
                "sitename": "SKOS",
                "enablewebservices": 1,
                "enablemobilewebservice": 1,
                "typeoflogin": 3,
                "launchurl": "https://skos.ii.uni.wroc.pl/admin/tool/mobile/launch.php",
                "identityproviders": [{
                    "name": "CAS",
                    "url": "https://skos.ii.uni.wroc.pl/login/index.php?authCASattras=CASattras"
                }]
            }
        }]);
        let sso_cfg = parse_public_config_response(&sso_json).unwrap();
        assert_eq!(
            sso_cfg.canonical_base_url().as_deref(),
            Some("https://skos.ii.uni.wroc.pl")
        );
        assert!(!sso_cfg.prefers_password_login());
        assert!(!sso_cfg.mobile_webservices_disabled());

        let pw_json = serde_json::json!([{
            "error": false,
            "data": {
                "wwwroot": "https://moodle.example.edu",
                "typeoflogin": 1,
                "enablewebservices": 1,
                "enablemobilewebservice": 1,
                "identityproviders": []
            }
        }]);
        let pw_cfg = parse_public_config_response(&pw_json).unwrap();
        assert!(pw_cfg.prefers_password_login());

        let disabled_json = serde_json::json!([{
            "error": false,
            "data": {
                "wwwroot": "https://moodle.example.edu",
                "enablewebservices": 1,
                "enablemobilewebservice": 0
            }
        }]);
        let disabled_cfg = parse_public_config_response(&disabled_json).unwrap();
        assert!(disabled_cfg.mobile_webservices_disabled());

        let err_json = serde_json::json!([{
            "error": true,
            "exception": {
                "errorcode": "servicenotavailable",
                "message": "Web services not available"
            }
        }]);
        assert!(matches!(
            parse_public_config_response(&err_json),
            Err(MoodleError::Api { errorcode, .. }) if errorcode == "servicenotavailable"
        ));
    }

    #[test]
    fn check_api_error_detects_moodle_exception_payload() {
        let err = serde_json::json!({
            "exception": "moodle_exception",
            "errorcode": "invalidtoken",
            "message": "Invalid token - token not found"
        });
        assert!(matches!(
            check_api_error(&err),
            Err(MoodleError::Api { errorcode, .. }) if errorcode == "invalidtoken"
        ));
        let invalid = MoodleError::Api {
            errorcode: "invalidtoken".into(),
            message: "Invalid token".into(),
        };
        assert!(invalid.is_invalid_token());
        assert!(invalid.user_message().contains("noodle auth"));
    }

    #[test]
    fn parse_courses_sorts_favourites_first_and_decodes_entities() {
        let raw: Vec<RawCourse> = serde_json::from_value(serde_json::json!([
            {
                "id": 2,
                "shortname": "PF",
                "fullname": "Functional &amp; Logic Programming",
                "isfavourite": false
            },
            {
                "id": 1,
                "shortname": "AiSD",
                "fullname": "Algorithms",
                "isfavourite": true
            }
        ]))
        .unwrap();
        let courses = parse_courses(raw);
        assert_eq!(courses.len(), 2);
        assert_eq!(courses[0].id, 1);
        assert_eq!(courses[1].fullname, "Functional & Logic Programming");
    }

    #[test]
    fn parse_sections_extracts_url_and_skips_invisible_modules() {
        let raw: Vec<RawSection> = serde_json::from_value(serde_json::json!([
            {
                "id": 10,
                "section": 1,
                "name": "Week 1",
                "visible": 1,
                "modules": [
                    {
                        "id": 100,
                        "name": "Docs",
                        "modname": "url",
                        "url": "https://moodle.local/mod/url/view.php?id=100",
                        "uservisible": true,
                        "contents": [
                            { "type": "url", "fileurl": "https://rust-lang.org" }
                        ]
                    },
                    {
                        "id": 101,
                        "name": "Hidden Quiz",
                        "modname": "quiz",
                        "uservisible": false
                    }
                ]
            }
        ]))
        .unwrap();
        let sections = parse_sections(raw);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].modules.len(), 1);
        assert_eq!(
            sections[0].modules[0].url.as_deref(),
            Some("https://rust-lang.org")
        );
    }

    #[test]
    fn strip_html_handles_paragraphs_lists_and_entities() {
        let html = "<p>Hello &amp; welcome!</p><ul><li>First</li><li>Second</li></ul>";
        assert_eq!(strip_html(html), "Hello & welcome!\n• First\n• Second");
    }

    #[test]
    fn strip_html_preserves_hyperlinks_without_duplicating_raw_urls() {
        let html = r#"<p>See <a href="https://example.edu/slides?a=1&amp;b=2">Lecture Slides</a> and <a href="https://rust-lang.org">https://rust-lang.org</a>.</p>"#;
        let text = strip_html(html);
        assert_eq!(
            text,
            "See [Lecture Slides](https://example.edu/slides?a=1&b=2) and https://rust-lang.org."
        );
        assert_eq!(
            extract_links(&text),
            vec![
                TextLink {
                    label: "Lecture Slides".into(),
                    url: "https://example.edu/slides?a=1&b=2".into(),
                },
                TextLink {
                    label: "https://rust-lang.org".into(),
                    url: "https://rust-lang.org".into(),
                },
            ]
        );
    }

    #[test]
    fn parse_forum_discussions_orders_pinned_then_recent() {
        let raw: Vec<RawDiscussion> = serde_json::from_value(serde_json::json!([
            {
                "id": 1,
                "discussion": 10,
                "name": "Regular post",
                "userfullname": "Prof. A",
                "timemodified": 200,
                "numreplies": "3",
                "pinned": false,
                "message": "<p>Body</p>"
            },
            {
                "id": 2,
                "discussion": 11,
                "name": "Pinned announcement",
                "userfullname": "Prof. B",
                "timemodified": 100,
                "numreplies": 0,
                "pinned": true,
                "message": "<p>Important</p>"
            }
        ]))
        .unwrap();
        let parsed = parse_forum_discussions(raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, 11);
        assert!(parsed[0].pinned);
        assert_eq!(parsed[1].num_replies, 3);
    }

    #[test]
    fn parse_assignment_details_extracts_status_and_files() {
        let raw: RawAssignment = serde_json::from_value(serde_json::json!({
            "id": 55,
            "cmid": 10122,
            "name": "Lab 2",
            "intro": "<p>Solve in O(n log n).</p>",
            "duedate": 1765670340,
            "introattachments": [
                { "filename": "spec.pdf", "filesize": 1200, "fileurl": "https://moodle/spec.pdf" }
            ]
        }))
        .unwrap();
        let status: AssignStatusResponse = serde_json::from_value(serde_json::json!({
            "lastattempt": {
                "gradingstatus": "graded",
                "submission": {
                    "status": "submitted",
                    "plugins": [{
                        "fileareas": [{
                            "files": [{ "filename": "sol.rs", "filesize": 500, "fileurl": "https://moodle/sol.rs" }]
                        }]
                    }]
                }
            },
            "feedback": { "gradefordisplay": "<b>10 / 10</b>" }
        }))
        .unwrap();
        let details = parse_assignment_details(raw, Some(status));
        assert_eq!(details.submission_status.as_deref(), Some("submitted"));
        assert_eq!(details.grade.as_deref(), Some("10 / 10"));
        assert_eq!(details.intro_attachments.len(), 1);
        assert_eq!(details.submission_files.len(), 1);
    }
}
