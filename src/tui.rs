use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, IsTerminal, Stdout},
    path::{Path, PathBuf},
    process::Command,
};

use crossterm::{
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use ratatui_image::{StatefulImage, picker::Picker};
use tokio::sync::mpsc;

use crate::{
    appearance::{Chrome, Theme},
    cache::DiskCache,
    config::Config,
    dates::{self, AcademicTerm, CivilDate},
    downloads,
    fake::DemoData,
    model::{
        AssignmentDetails, Course, ForumDiscussion, ForumPost, Module, ModuleFile, ModuleKind,
        Section, format_bytes,
    },
    moodle::{self, MoodleClient, TextLink},
    paths, preview,
    session::Session,
    settings::{Settings, SettingsAction},
    state::{self, LocalEntry, LocalState, Score},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Courses,
    Content,
}

enum ContentView {
    Outline,
    Detail {
        section_id: u64,
        section_name: String,
        module: Module,
        scroll: u16,
        selected_file: usize,
        loading_page: bool,
    },
    ImagePreview {
        section_id: u64,
        section_name: String,
        module: Option<Module>,
        title: String,
        selected_file: usize,
        image: Box<preview::ImageState>,
    },
    TextPreview {
        section_id: u64,
        section_name: String,
        module: Option<Module>,
        local_entry_id: Option<u64>,
        selected_file: usize,
        filename: String,
        path: PathBuf,
        content: String,
        scroll: u16,
    },
    ForumDiscussions {
        section_id: u64,
        section_name: String,
        module: Module,
        selected: ListState,
        loading: bool,
    },
    ForumThread {
        section_id: u64,
        section_name: String,
        module: Module,
        discussion: ForumDiscussion,
        scroll: u16,
        selected_attachment: usize,
        loading: bool,
    },
    AssignmentView {
        section_id: u64,
        section_name: String,
        module: Module,
        scroll: u16,
        selected_file: usize,
        loading: bool,
    },
}

enum LocalModalMode {
    AttachFile {
        section_id: u64,
        section_name: String,
    },
    AttachPdf {
        section_id: u64,
        entry_id: u64,
        entry_name: String,
        open_after: bool,
    },
    SetMarks {
        section_id: u64,
        section_name: String,
    },
}

struct AddLocalModal {
    mode: LocalModalMode,
    input: String,
    hint: String,
}

struct LinkPickerModal {
    section_id: u64,
    section_name: String,
    links: Vec<TextLink>,
    selected: ListState,
    marked: BTreeSet<usize>,
}

struct ThemePickerModal {
    selected: ListState,
    list_area: Rect,
}

#[derive(Clone)]
struct DeadlineItem {
    course_id: u64,
    course_shortname: String,
    cmid: u64,
    name: String,
    due_date: i64,
    details: AssignmentDetails,
}

struct DeadlinesModal {
    items: Vec<DeadlineItem>,
    selected: ListState,
    loading: bool,
}

#[derive(Clone)]
enum SidebarRow {
    YearGroup {
        key: Option<AcademicTerm>,
        label: String,
        count: usize,
        is_current: bool,
        collapsed: bool,
    },
    Course(Course),
}

#[derive(Clone)]
enum OutlineRow {
    Section {
        section_id: u64,
        name: String,
        summary: String,
        module_count: usize,
        done_count: usize,
        done: bool,
        score: Option<Score>,
        is_current_week: bool,
        collapsed: bool,
    },
    Module {
        section_id: u64,
        section_name: String,
        module: Module,
        done: bool,
    },
    LocalFile {
        section_id: u64,
        section_name: String,
        entry: LocalEntry,
        done: bool,
    },
}

struct LiveSession {
    client: MoodleClient,
    user_id: u64,
    cache: DiskCache,
    loading_courses_list: bool,
    loading_sections: BTreeSet<u64>,
    refreshed_sections: BTreeSet<u64>,
}

#[derive(Clone, Copy)]
enum OpenAfter {
    None,
    XdgOpen,
    InlineImage,
    InlineText,
}

struct FileDownloadDone {
    result: Result<PathBuf, String>,
    filename: String,
    section_id: u64,
    section_name: String,
    module: Module,
    selected_file: usize,
    open_after: OpenAfter,
}

enum BgMessage {
    CoursesLoaded(Result<Vec<Course>, String>),
    SectionsLoaded {
        course_id: u64,
        result: Result<Vec<Section>, String>,
    },
    PageLoaded {
        course_id: u64,
        module_id: u64,
        result: Result<String, String>,
    },
    DownloadProgress {
        current: usize,
        total: usize,
        filename: String,
    },
    FileDownloaded(Box<FileDownloadDone>),
    BatchDownloadFinished {
        succeeded: usize,
        failed: usize,
        label: String,
    },
    ForumDiscussionsLoaded {
        module_id: u64,
        result: Result<Vec<ForumDiscussion>, String>,
    },
    ForumPostsLoaded {
        discussion_id: u64,
        result: Result<Vec<ForumPost>, String>,
    },
    AssignmentLoaded {
        module_id: u64,
        result: Result<AssignmentDetails, String>,
    },
    DeadlinesLoaded(Result<Vec<(u64, AssignmentDetails)>, String>),
    CompileFinished {
        section_id: u64,
        entry_id: u64,
        entry_name: String,
        source_path: String,
        result: Result<String, String>,
    },
}

pub struct App {
    site_label: String,
    is_demo: bool,
    live: Option<LiveSession>,
    bg_tx: mpsc::UnboundedSender<BgMessage>,
    bg_rx: mpsc::UnboundedReceiver<BgMessage>,
    picker: Option<Picker>,
    config: Config,
    local_state: LocalState,
    courses: Vec<Course>,
    sections: BTreeMap<u64, Vec<Section>>,
    forum_discussions: BTreeMap<u64, Vec<ForumDiscussion>>,
    discussion_posts: BTreeMap<u64, Vec<ForumPost>>,
    assignments: BTreeMap<u64, AssignmentDetails>,
    show_hidden: bool,
    focus: Focus,
    view: ContentView,
    active_course_id: Option<u64>,
    selected_course: ListState,
    selected_row: ListState,
    collapsed_years: BTreeSet<Option<AcademicTerm>>,
    initialized_year_folds: bool,
    collapsed_sections: BTreeSet<u64>,
    initialized_fold_courses: BTreeSet<u64>,
    filter_active: bool,
    filter_query: String,
    settings: Option<Settings>,
    theme_picker: Option<ThemePickerModal>,
    deadlines_modal: Option<DeadlinesModal>,
    show_help: bool,
    add_local_modal: Option<AddLocalModal>,
    link_picker: Option<LinkPickerModal>,
    pending_editor: Option<PathBuf>,
    status: String,
    courses_area: Rect,
    course_search_area: Rect,
    content_area: Rect,
    pointer: Option<Position>,
    should_quit: bool,
}

impl App {
    pub fn from_demo(demo: DemoData, config: Config) -> Self {
        let mut selected_course = ListState::default();
        if !demo.courses.is_empty() {
            selected_course.select(Some(0));
        }
        let mut selected_row = ListState::default();
        selected_row.select(Some(0));

        let (bg_tx, bg_rx) = mpsc::unbounded_channel();
        let theme_picker =
            (!config.theme_configured).then(|| ThemePickerModal::for_theme(config.theme));
        let mut app = Self {
            site_label: demo.site_name,
            is_demo: true,
            live: None,
            bg_tx,
            bg_rx,
            picker: None,
            config,
            local_state: LocalState::default(),
            courses: demo.courses,
            sections: demo.sections,
            forum_discussions: demo.forum_discussions,
            discussion_posts: demo.discussion_posts,
            assignments: demo.assignments,
            show_hidden: false,
            focus: Focus::Courses,
            view: ContentView::Outline,
            active_course_id: None,
            selected_course,
            selected_row,
            collapsed_years: BTreeSet::new(),
            initialized_year_folds: false,
            collapsed_sections: BTreeSet::new(),
            initialized_fold_courses: BTreeSet::new(),
            filter_active: false,
            filter_query: String::new(),
            settings: None,
            theme_picker,
            deadlines_modal: None,
            show_help: false,
            add_local_modal: None,
            link_picker: None,
            pending_editor: None,
            status: "Offline demo mode (--fake)".into(),
            courses_area: Rect::default(),
            course_search_area: Rect::default(),
            content_area: Rect::default(),
            pointer: None,
            should_quit: false,
        };
        app.init_year_folds();
        app.apply_initial_week_fold();
        app
    }

    pub fn from_live(
        session: Session,
        config: Config,
        local_state: LocalState,
        cache: DiskCache,
    ) -> Result<Self, String> {
        let client = MoodleClient::new(&session.base_url, &session.wstoken)
            .map_err(|err| err.to_string())?;
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();

        let courses = cache.courses.clone();
        let sections = cache.sections.clone();
        let mut selected_course = ListState::default();
        if !courses.is_empty() {
            selected_course.select(Some(0));
        }
        let mut selected_row = ListState::default();
        selected_row.select(Some(0));

        let status = if courses.is_empty() {
            "Loading courses...".into()
        } else {
            "Loaded from cache — refreshing...".into()
        };

        let live = LiveSession {
            client,
            user_id: session.user_id,
            cache,
            loading_courses_list: false,
            loading_sections: BTreeSet::new(),
            refreshed_sections: BTreeSet::new(),
        };

        let theme_picker =
            (!config.theme_configured).then(|| ThemePickerModal::for_theme(config.theme));
        let mut app = Self {
            site_label: session.site_name,
            is_demo: false,
            live: Some(live),
            bg_tx,
            bg_rx,
            picker: None,
            config,
            local_state,
            courses,
            sections,
            forum_discussions: BTreeMap::new(),
            discussion_posts: BTreeMap::new(),
            assignments: BTreeMap::new(),
            show_hidden: false,
            focus: Focus::Courses,
            view: ContentView::Outline,
            active_course_id: None,
            selected_course,
            selected_row,
            collapsed_years: BTreeSet::new(),
            initialized_year_folds: false,
            collapsed_sections: BTreeSet::new(),
            initialized_fold_courses: BTreeSet::new(),
            filter_active: false,
            filter_query: String::new(),
            settings: None,
            theme_picker,
            deadlines_modal: None,
            show_help: false,
            add_local_modal: None,
            link_picker: None,
            pending_editor: None,
            status,
            courses_area: Rect::default(),
            course_search_area: Rect::default(),
            content_area: Rect::default(),
            pointer: None,
            should_quit: false,
        };
        app.init_year_folds();
        app.clamp_selections();
        app.apply_initial_week_fold();
        Ok(app)
    }

    fn set_picker(&mut self, picker: Picker) {
        self.picker = Some(picker);
    }

    fn start_initial_refresh(&mut self) {
        self.request_courses_refresh();
        if let Some(course_id) = self.active_course_id() {
            self.request_sections_refresh(course_id, false);
        }
    }

    fn request_courses_refresh(&mut self) {
        let Some(live) = &mut self.live else {
            return;
        };
        if live.loading_courses_list {
            return;
        }
        live.loading_courses_list = true;
        let client = live.client.clone();
        let user_id = live.user_id;
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_user_courses(user_id)
                .await
                .map_err(|err| err.user_message());
            let _ = tx.send(BgMessage::CoursesLoaded(result));
        });
    }

    fn request_sections_refresh(&mut self, course_id: u64, force: bool) {
        let Some(live) = &mut self.live else {
            return;
        };
        if live.loading_sections.contains(&course_id) {
            return;
        }
        if !force && live.refreshed_sections.contains(&course_id) {
            return;
        }
        live.loading_sections.insert(course_id);
        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_course_contents(course_id)
                .await
                .map_err(|err| err.user_message());
            let _ = tx.send(BgMessage::SectionsLoaded { course_id, result });
        });
    }

    fn handle_bg_message(&mut self, msg: BgMessage) {
        match msg {
            BgMessage::CoursesLoaded(result) => {
                if let Some(live) = &mut self.live {
                    live.loading_courses_list = false;
                }
                match result {
                    Ok(courses) => {
                        let prev_course_id = self.active_course_id();
                        let count = courses.len();
                        self.courses = courses.clone();
                        if let Some(live) = &mut self.live {
                            live.cache.set_courses(courses);
                            let _ = live.cache.save();
                        }
                        self.restore_course_selection(prev_course_id);
                        self.status = format!("Synced {count} courses");
                        if let Some(course_id) = self.active_course_id() {
                            self.request_sections_refresh(course_id, false);
                        }
                    }
                    Err(err) => {
                        self.status = format!("Refresh failed: {err}");
                    }
                }
            }
            BgMessage::SectionsLoaded { course_id, result } => {
                if let Some(live) = &mut self.live {
                    live.loading_sections.remove(&course_id);
                }
                match result {
                    Ok(sections) => {
                        let section_count = sections.len();
                        self.sections.insert(course_id, sections.clone());
                        if let Some(live) = &mut self.live {
                            live.refreshed_sections.insert(course_id);
                            live.cache.set_sections(course_id, sections);
                            let _ = live.cache.save();
                        }
                        if self.active_course_id() == Some(course_id) {
                            self.apply_initial_week_fold();
                            self.clamp_selections();
                            self.status = format!("Synced {section_count} sections");
                        }
                    }
                    Err(err) => {
                        if self.active_course_id() == Some(course_id) {
                            self.status = format!("Failed to load course: {err}");
                        }
                    }
                }
            }
            BgMessage::PageLoaded {
                course_id,
                module_id,
                result,
            } => match result {
                Ok(content) => {
                    if let Some(sections) = self.sections.get_mut(&course_id) {
                        for section in sections {
                            if let Some(module) =
                                section.modules.iter_mut().find(|m| m.id == module_id)
                            {
                                module.page_content = Some(content.clone());
                            }
                        }
                    }
                    if let ContentView::Detail {
                        module,
                        loading_page,
                        ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        module.page_content = Some(content);
                        *loading_page = false;
                    }
                    self.status = "Page loaded".into();
                }
                Err(err) => {
                    if let ContentView::Detail {
                        module,
                        loading_page,
                        ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        *loading_page = false;
                    }
                    self.status = format!("Failed to load page: {err}");
                }
            },
            BgMessage::DownloadProgress {
                current,
                total,
                filename,
            } => {
                self.status = format!("Downloading {current}/{total}: {filename}...");
            }
            BgMessage::FileDownloaded(done) => {
                let FileDownloadDone {
                    result,
                    filename,
                    section_id,
                    section_name,
                    module,
                    selected_file,
                    open_after,
                } = *done;
                match result {
                    Ok(path) => match open_after {
                        OpenAfter::None => {
                            self.status = format!("Saved {}", path.display());
                        }
                        OpenAfter::XdgOpen => {
                            match downloads::open_with_xdg(&path.to_string_lossy()) {
                                Ok(()) => self.status = format!("Opened {filename}"),
                                Err(err) => self.status = format!("xdg-open failed: {err}"),
                            }
                        }
                        OpenAfter::InlineImage => {
                            let title = module.name.clone();
                            self.open_local_image(
                                section_id,
                                section_name,
                                Some(module),
                                title,
                                selected_file,
                                &path,
                            );
                        }
                        OpenAfter::InlineText => {
                            self.open_local_text(
                                section_id,
                                section_name,
                                Some(module),
                                None,
                                selected_file,
                                filename,
                                path,
                            );
                        }
                    },
                    Err(err) => {
                        self.status = format!("Download failed ({filename}): {err}");
                    }
                }
            }
            BgMessage::BatchDownloadFinished {
                succeeded,
                failed,
                label,
            } => {
                if failed == 0 {
                    self.status = format!("Downloaded {succeeded} files ({label})");
                } else {
                    self.status =
                        format!("Downloaded {succeeded} files, {failed} failed ({label})");
                }
            }
            BgMessage::ForumDiscussionsLoaded { module_id, result } => match result {
                Ok(discussions) => {
                    let count = discussions.len();
                    self.forum_discussions.insert(module_id, discussions);
                    if let ContentView::ForumDiscussions {
                        module,
                        selected,
                        loading,
                        ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        *loading = false;
                        if count > 0 && selected.selected().is_none() {
                            selected.select(Some(0));
                        }
                    }
                    self.status = format!("Loaded {count} discussions");
                }
                Err(err) => {
                    if let ContentView::ForumDiscussions {
                        module, loading, ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        *loading = false;
                    }
                    self.status = format!("Failed to load forum: {err}");
                }
            },
            BgMessage::ForumPostsLoaded {
                discussion_id,
                result,
            } => match result {
                Ok(posts) => {
                    let count = posts.len();
                    self.discussion_posts.insert(discussion_id, posts);
                    if let ContentView::ForumThread {
                        discussion,
                        loading,
                        ..
                    } = &mut self.view
                        && discussion.id == discussion_id
                    {
                        *loading = false;
                    }
                    self.status = format!("Loaded {count} posts");
                }
                Err(err) => {
                    if let ContentView::ForumThread {
                        discussion,
                        loading,
                        ..
                    } = &mut self.view
                        && discussion.id == discussion_id
                    {
                        *loading = false;
                    }
                    self.status = format!("Failed to load thread: {err}");
                }
            },
            BgMessage::AssignmentLoaded { module_id, result } => match result {
                Ok(details) => {
                    self.assignments.insert(module_id, details);
                    if let ContentView::AssignmentView {
                        module, loading, ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        *loading = false;
                    }
                    self.status = "Loaded assignment details".into();
                }
                Err(err) => {
                    if let ContentView::AssignmentView {
                        module, loading, ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        *loading = false;
                    }
                    self.status = format!("Failed to load assignment: {err}");
                }
            },
            BgMessage::DeadlinesLoaded(result) => match result {
                Ok(entries) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    let week_ago = now - 7 * 86_400;
                    let mut items = Vec::new();
                    for (course_id, details) in entries {
                        self.assignments.insert(details.cmid, details.clone());
                        if let Some(due_date) = details.due_date
                            && due_date >= week_ago
                        {
                            let shortname = self
                                .courses
                                .iter()
                                .find(|c| c.id == course_id)
                                .map(|c| c.shortname.clone())
                                .unwrap_or_else(|| format!("Course {course_id}"));
                            items.push(DeadlineItem {
                                course_id,
                                course_shortname: shortname,
                                cmid: details.cmid,
                                name: details.name.clone(),
                                due_date,
                                details,
                            });
                        }
                    }
                    items.sort_by_key(|item| item.due_date);
                    let count = items.len();
                    if let Some(modal) = &mut self.deadlines_modal {
                        modal.items = items;
                        modal.loading = false;
                        if count > 0 {
                            modal.selected.select(Some(0));
                        }
                    }
                    self.status = format!("Found {count} upcoming deadlines");
                }
                Err(err) => {
                    if let Some(modal) = &mut self.deadlines_modal {
                        modal.loading = false;
                    }
                    self.status = format!("Failed to load deadlines: {err}");
                }
            },
            BgMessage::CompileFinished {
                section_id,
                entry_id,
                entry_name,
                source_path,
                result,
            } => match result {
                Ok(compiler) => {
                    if let Some(pdf) = state::detect_companion_pdf(&source_path) {
                        self.local_state
                            .set_local_pdf(section_id, entry_id, Some(pdf.clone()));
                        self.persist_local_state();
                        let pdf_name = Path::new(&pdf)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or(pdf);
                        self.status = format!("Compiled {entry_name} ({compiler}) → {pdf_name}");
                    } else {
                        self.status = format!("Compiled {entry_name} ({compiler})");
                    }
                }
                Err(err) => {
                    self.status = format!("Compile failed ({entry_name}): {err}");
                }
            },
        }
    }

    fn compile_local_entry(&mut self, section_id: u64, entry_id: u64) {
        let Some(entry) = self
            .local_state
            .local_entries(section_id)
            .iter()
            .find(|e| e.id == entry_id)
            .cloned()
        else {
            return;
        };
        if !state::is_typst_or_latex(&entry.path) {
            self.status = "Only .typ and .tex files can be compiled".into();
            return;
        }
        let expanded = paths::expand_tilde(&entry.path);
        if !expanded.is_file() {
            self.status = format!("File not found: {}", expanded.display());
            return;
        }
        let is_typst = entry.path.trim().to_ascii_lowercase().ends_with(".typ");
        let compiler = if is_typst { "typst" } else { "pdflatex" };
        let tx = self.bg_tx.clone();
        let entry_name = entry.name.clone();
        let source_path = entry.path.clone();
        self.status = format!("Compiling {entry_name} with {compiler}...");

        tokio::task::spawn_blocking(move || {
            let parent = expanded
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let output = if is_typst {
                Command::new("typst")
                    .arg("compile")
                    .arg(&expanded)
                    .current_dir(&parent)
                    .output()
            } else {
                Command::new("pdflatex")
                    .arg("-interaction=nonstopmode")
                    .arg("-halt-on-error")
                    .arg(&expanded)
                    .current_dir(&parent)
                    .output()
            };
            let result = match output {
                Ok(out) if out.status.success() => Ok(compiler.to_owned()),
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let first_line = stderr
                        .lines()
                        .chain(stdout.lines())
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("compiler exited with error");
                    Err(first_line.to_owned())
                }
                Err(err) => Err(format!("could not run {compiler}: {err}")),
            };
            let _ = tx.send(BgMessage::CompileFinished {
                section_id,
                entry_id,
                entry_name,
                source_path,
                result,
            });
        });
    }

    fn open_deadlines_modal(&mut self) {
        if self.live.is_none() {
            let mut items = Vec::new();
            for (course_id, sections) in &self.sections {
                let shortname = self
                    .courses
                    .iter()
                    .find(|c| c.id == *course_id)
                    .map(|c| c.shortname.clone())
                    .unwrap_or_default();
                for section in sections {
                    for module in &section.modules {
                        if let Some(details) = self.assignments.get(&module.id)
                            && let Some(due_date) = details.due_date
                        {
                            items.push(DeadlineItem {
                                course_id: *course_id,
                                course_shortname: shortname.clone(),
                                cmid: details.cmid,
                                name: details.name.clone(),
                                due_date,
                                details: details.clone(),
                            });
                        }
                    }
                }
            }
            items.sort_by_key(|i| i.due_date);
            let mut selected = ListState::default();
            if !items.is_empty() {
                selected.select(Some(0));
            }
            self.deadlines_modal = Some(DeadlinesModal {
                items,
                selected,
                loading: false,
            });
            return;
        }

        let today = CivilDate::today_utc();
        let current_term = AcademicTerm::from_date(today);
        let visible = self.visible_courses();
        let mut target_ids: Vec<u64> = visible
            .iter()
            .filter(|c| {
                dates::detect_course_term(&c.fullname, &c.shortname, c.startdate, c.enddate, today)
                    == Some(current_term)
            })
            .map(|c| c.id)
            .collect();
        if target_ids.is_empty() {
            target_ids = visible.iter().map(|c| c.id).collect();
        }

        self.deadlines_modal = Some(DeadlinesModal {
            items: Vec::new(),
            selected: ListState::default(),
            loading: true,
        });
        let Some(live) = &self.live else {
            return;
        };
        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        self.status = "Loading upcoming deadlines...".into();
        tokio::spawn(async move {
            let result = client
                .get_courses_assignments(&target_ids)
                .await
                .map_err(|err| err.user_message());
            let _ = tx.send(BgMessage::DeadlinesLoaded(result));
        });
    }

    fn request_forum_discussions(&mut self, module: &Module) {
        let Some(live) = &self.live else {
            return;
        };
        let Some(forum_id) = module.instance else {
            self.status = "Forum instance ID unavailable".into();
            return;
        };
        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        let module_id = module.id;
        self.status = format!("Loading `{}`...", module.name);
        tokio::spawn(async move {
            let result = client
                .get_forum_discussions(forum_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(BgMessage::ForumDiscussionsLoaded { module_id, result });
        });
    }

    fn request_discussion_posts(&mut self, discussion_id: u64, subject: &str) {
        let Some(live) = &self.live else {
            return;
        };
        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        self.status = format!("Loading thread `{subject}`...");
        tokio::spawn(async move {
            let result = client
                .get_discussion_posts(discussion_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(BgMessage::ForumPostsLoaded {
                discussion_id,
                result,
            });
        });
    }

    fn request_assignment_details(&mut self, course_id: u64, module: &Module) {
        let Some(live) = &self.live else {
            return;
        };
        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        let module_id = module.id;
        let instance = module.instance;
        self.status = format!("Loading `{}`...", module.name);
        tokio::spawn(async move {
            let result = client
                .get_assignment_details(course_id, module_id, instance)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(BgMessage::AssignmentLoaded { module_id, result });
        });
    }

    fn request_page_load(&mut self, course_id: u64, module: &Module) {
        let Some(live) = &self.live else {
            return;
        };
        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        let module_id = module.id;
        let fallback_url = module
            .contents
            .first()
            .map(|f| f.fileurl.clone())
            .filter(|u| !u.is_empty());

        self.status = format!("Loading page `{}`...", module.name);
        tokio::spawn(async move {
            let result = match client.get_course_pages(course_id).await {
                Ok(pages) if pages.contains_key(&module_id) => {
                    Ok(pages.get(&module_id).cloned().unwrap_or_default())
                }
                _ => match fallback_url {
                    Some(url) => client
                        .fetch_authenticated_text(&url)
                        .await
                        .map(|html| moodle::strip_html(&html))
                        .map_err(|err| err.to_string()),
                    None => Err("page content is not available via Moodle API".into()),
                },
            };
            let _ = tx.send(BgMessage::PageLoaded {
                course_id,
                module_id,
                result,
            });
        });
    }

    fn course_download_dir(&self, course: &Course) -> Result<PathBuf, String> {
        self.config
            .resolved_course_download_dir(course)
            .map_err(|err| err.to_string())
    }

    fn open_or_download_file(
        &mut self,
        section_id: u64,
        section_name: String,
        module: Module,
        selected_file: usize,
        open_after: OpenAfter,
    ) {
        let Some(file) = module.contents.get(selected_file).cloned() else {
            self.status = "No file attached to this entry".into();
            return;
        };
        let Some(course) = self.active_course().cloned() else {
            return;
        };
        let course_dir = match self.course_download_dir(&course) {
            Ok(dir) => dir,
            Err(err) => {
                self.status = err;
                return;
            }
        };
        let dest = downloads::target_path_in_dir(&course_dir, &section_name, &file);

        // If opening (not explicitly forcing download) and already downloaded locally, reuse it!
        if !matches!(open_after, OpenAfter::None) && downloads::is_downloaded(&dest, file.filesize)
        {
            match open_after {
                OpenAfter::XdgOpen => match downloads::open_with_xdg(&dest.to_string_lossy()) {
                    Ok(()) => self.status = format!("Opened {}", file.filename),
                    Err(err) => self.status = format!("xdg-open failed: {err}"),
                },
                OpenAfter::InlineImage => {
                    let title = module.name.clone();
                    self.open_local_image(
                        section_id,
                        section_name,
                        Some(module),
                        title,
                        selected_file,
                        &dest,
                    );
                }
                OpenAfter::InlineText => {
                    self.open_local_text(
                        section_id,
                        section_name,
                        Some(module),
                        None,
                        selected_file,
                        file.filename,
                        dest,
                    );
                }
                OpenAfter::None => {}
            }
            return;
        }

        let Some(live) = &self.live else {
            self.status = format!(
                "Demo mode: would save `{}` to {}",
                file.filename,
                dest.display()
            );
            return;
        };
        if file.fileurl.is_empty() {
            self.status = format!("No download URL for `{}`", file.filename);
            return;
        }

        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        let filename = file.filename.clone();
        let fileurl = file.fileurl.clone();
        self.status = format!("Downloading {filename}...");

        tokio::spawn(async move {
            let result = client
                .download_file(&fileurl, &dest)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(BgMessage::FileDownloaded(Box::new(FileDownloadDone {
                result,
                filename,
                section_id,
                section_name,
                module,
                selected_file,
                open_after,
            })));
        });
    }

    fn download_batch(&mut self, jobs: Vec<(String, ModuleFile)>, label: String) {
        if jobs.is_empty() {
            self.status = format!("No downloadable files in {label}");
            return;
        }
        let Some(course) = self.active_course().cloned() else {
            return;
        };
        let course_dir = match self.course_download_dir(&course) {
            Ok(dir) => dir,
            Err(err) => {
                self.status = err;
                return;
            }
        };
        let Some(live) = &self.live else {
            self.status = format!(
                "Demo mode: would download {} files from {label} into {}",
                jobs.len(),
                course_dir.display()
            );
            return;
        };

        let client = live.client.clone();
        let tx = self.bg_tx.clone();
        let total = jobs.len();
        self.status = format!("Downloading {total} files ({label})...");

        tokio::spawn(async move {
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            for (idx, (section_name, file)) in jobs.into_iter().enumerate() {
                if file.fileurl.is_empty() {
                    failed += 1;
                    continue;
                }
                let _ = tx.send(BgMessage::DownloadProgress {
                    current: idx + 1,
                    total,
                    filename: file.filename.clone(),
                });
                let dest = downloads::target_path_in_dir(&course_dir, &section_name, &file);
                match client.download_file(&file.fileurl, &dest).await {
                    Ok(_) => succeeded += 1,
                    Err(_) => failed += 1,
                }
            }
            let _ = tx.send(BgMessage::BatchDownloadFinished {
                succeeded,
                failed,
                label,
            });
        });
    }

    fn open_local_image(
        &mut self,
        section_id: u64,
        section_name: String,
        module: Option<Module>,
        title: String,
        selected_file: usize,
        path: &Path,
    ) {
        let Some(picker) = &self.picker else {
            match downloads::open_with_xdg(&path.to_string_lossy()) {
                Ok(()) => self.status = format!("Opened {}", path.display()),
                Err(err) => self.status = format!("xdg-open failed: {err}"),
            }
            return;
        };
        match preview::load_image(picker, path) {
            Ok(image) => {
                let (w, h) = image.dimensions;
                self.status = format!("Image preview ({w}×{h}) — press o to open externally");
                self.view = ContentView::ImagePreview {
                    section_id,
                    section_name,
                    module,
                    title,
                    selected_file,
                    image: Box::new(image),
                };
            }
            Err(err) => {
                self.status = format!("Inline preview failed ({err}) — opening externally");
                let _ = downloads::open_with_xdg(&path.to_string_lossy());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_local_text(
        &mut self,
        section_id: u64,
        section_name: String,
        module: Option<Module>,
        local_entry_id: Option<u64>,
        selected_file: usize,
        filename: String,
        path: PathBuf,
    ) {
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let content = if filename.to_ascii_lowercase().ends_with(".html")
                    || filename.to_ascii_lowercase().ends_with(".htm")
                {
                    moodle::strip_html(&raw)
                } else {
                    raw
                };
                self.status = if local_entry_id.is_some() {
                    format!("Previewing {filename} — e Edit  p PDF  o External")
                } else {
                    format!("Previewing {filename} — e Edit  o External")
                };
                self.view = ContentView::TextPreview {
                    section_id,
                    section_name,
                    module,
                    local_entry_id,
                    selected_file,
                    filename,
                    path,
                    content,
                    scroll: 0,
                };
            }
            Err(_) => {
                let _ = downloads::open_with_xdg(&path.to_string_lossy());
                self.status = format!("Opened {filename}");
            }
        }
    }

    fn open_local_entry(&mut self, section_id: u64, section_name: String, entry: &LocalEntry) {
        if state::is_typst_or_latex(&entry.path) {
            self.open_or_link_companion_pdf(section_id, entry.id, false);
            return;
        }
        self.preview_or_open_local_file(section_id, section_name, entry);
    }

    fn preview_or_open_local_file(
        &mut self,
        section_id: u64,
        section_name: String,
        entry: &LocalEntry,
    ) {
        let expanded = paths::expand_tilde(&entry.path);
        if !expanded.exists() {
            self.status = format!("File not found: {}", expanded.display());
            return;
        }
        let probe = ModuleFile {
            filename: entry.name.clone(),
            filepath: String::new(),
            filesize: 0,
            fileurl: String::new(),
            timemodified: None,
            mimetype: None,
        };
        if downloads::is_image_file(&probe) {
            self.open_local_image(
                section_id,
                section_name,
                None,
                entry.name.clone(),
                0,
                &expanded,
            );
        } else if downloads::is_text_file(&probe) {
            self.open_local_text(
                section_id,
                section_name,
                None,
                Some(entry.id),
                0,
                entry.name.clone(),
                expanded,
            );
        } else {
            match downloads::open_with_xdg(&expanded.to_string_lossy()) {
                Ok(()) => self.status = format!("Opened {}", entry.name),
                Err(err) => self.status = format!("xdg-open failed: {err}"),
            }
        }
    }

    fn open_or_link_companion_pdf(&mut self, section_id: u64, entry_id: u64, force_prompt: bool) {
        let Some(entry) = self
            .local_state
            .local_entries(section_id)
            .iter()
            .find(|e| e.id == entry_id)
            .cloned()
        else {
            return;
        };

        if !force_prompt {
            // 1. Try existing linked PDF.
            if let Some(pdf_raw) = &entry.pdf_path {
                let expanded = paths::expand_tilde(pdf_raw);
                if expanded.is_file() {
                    match downloads::open_with_xdg(&expanded.to_string_lossy()) {
                        Ok(()) => self.status = format!("Opened PDF: {}", expanded.display()),
                        Err(err) => self.status = format!("xdg-open failed: {err}"),
                    }
                    return;
                }
            }
            // 2. Auto-detect sibling .pdf (e.g. compiled after attaching).
            if let Some(detected) = state::detect_companion_pdf(&entry.path) {
                self.local_state
                    .set_local_pdf(section_id, entry_id, Some(detected.clone()));
                self.persist_local_state();
                let expanded = paths::expand_tilde(&detected);
                match downloads::open_with_xdg(&expanded.to_string_lossy()) {
                    Ok(()) => self.status = format!("Linked & opened PDF: {detected}"),
                    Err(err) => self.status = format!("Linked {detected}, xdg-open failed: {err}"),
                }
                return;
            }
        }

        // 3. Open modal to let user manually pick/edit the companion PDF.
        let initial = entry.pdf_path.clone().unwrap_or_else(|| {
            let expanded = paths::expand_tilde(&entry.path);
            expanded
                .parent()
                .map(|p| format!("{}/", p.to_string_lossy().trim_end_matches('/')))
                .unwrap_or_else(|| "~/".into())
        });
        let hint = if force_prompt {
            "Tab to complete PDF path, Enter to save (leave empty to unlink)".into()
        } else {
            "No sibling .pdf found — pick a PDF manually (Tab completes)".into()
        };
        self.add_local_modal = Some(AddLocalModal {
            mode: LocalModalMode::AttachPdf {
                section_id,
                entry_id,
                entry_name: entry.name,
                open_after: !force_prompt,
            },
            input: initial,
            hint,
        });
    }

    fn refresh_companion_pdf_for_path(&mut self, edited_path: &Path) {
        let mut updated_name: Option<String> = None;
        for entries in self.local_state.local_files.values_mut() {
            for entry in entries.iter_mut() {
                if entry.pdf_path.is_none()
                    && paths::expand_tilde(&entry.path) == edited_path
                    && let Some(pdf) = state::detect_companion_pdf(&entry.path)
                {
                    entry.pdf_path = Some(pdf);
                    updated_name = Some(entry.name.clone());
                }
            }
        }
        if let Some(name) = updated_name {
            self.persist_local_state();
            self.status = format!("Auto-linked companion PDF for {name}");
        }
    }

    fn take_pending_editor(&mut self) -> Option<PathBuf> {
        self.pending_editor.take()
    }

    fn preferred_open_mode(file: &ModuleFile) -> OpenAfter {
        if downloads::is_image_file(file) {
            OpenAfter::InlineImage
        } else if downloads::is_text_file(file) {
            OpenAfter::InlineText
        } else {
            OpenAfter::XdgOpen
        }
    }

    fn init_year_folds(&mut self) {
        if self.initialized_year_folds || self.courses.is_empty() {
            return;
        }
        self.initialized_year_folds = true;

        let today = CivilDate::today_utc();
        let current_term = AcademicTerm::from_date(today);
        let visible = self.visible_courses();
        let mut keys: Vec<Option<AcademicTerm>> = visible
            .iter()
            .map(|c| {
                dates::detect_course_term(&c.fullname, &c.shortname, c.startdate, c.enddate, today)
            })
            .collect();
        keys.sort_by(|a, b| b.cmp(a));
        keys.dedup();

        let open_key = if keys.contains(&Some(current_term)) {
            Some(current_term)
        } else {
            keys.first().copied().flatten()
        };

        self.collapsed_years.clear();
        for key in &keys {
            if *key != open_key {
                self.collapsed_years.insert(*key);
            }
        }

        let rows = self.sidebar_rows();
        if let Some((idx, course_id)) = rows.iter().enumerate().find_map(|(i, row)| match row {
            SidebarRow::Course(c) => Some((i, c.id)),
            SidebarRow::YearGroup { .. } => None,
        }) {
            self.selected_course.select(Some(idx));
            self.active_course_id = Some(course_id);
        } else if !rows.is_empty() {
            self.selected_course.select(Some(0));
        }
    }

    fn visible_courses(&self) -> Vec<&Course> {
        let has_visible = self.courses.iter().any(|c| !c.hidden);
        self.courses
            .iter()
            .filter(|course| self.show_hidden || !course.hidden || !has_visible)
            .collect()
    }

    fn sidebar_rows(&self) -> Vec<SidebarRow> {
        let query = if self.focus == Focus::Courses {
            self.filter_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };
        let today = CivilDate::today_utc();
        let current_term = AcademicTerm::from_date(today);

        let mut groups: BTreeMap<Option<AcademicTerm>, Vec<&Course>> = BTreeMap::new();
        for course in self.visible_courses() {
            if !query.is_empty()
                && !course.fullname.to_ascii_lowercase().contains(&query)
                && !course.shortname.to_ascii_lowercase().contains(&query)
            {
                continue;
            }
            let key = dates::detect_course_term(
                &course.fullname,
                &course.shortname,
                course.startdate,
                course.enddate,
                today,
            );
            groups.entry(key).or_default().push(course);
        }

        let mut ordered_keys: Vec<Option<AcademicTerm>> = groups.keys().copied().collect();
        ordered_keys.sort_by(|a, b| match (a, b) {
            (Some(ta), Some(tb)) => tb.cmp(ta),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });

        let mut rows = Vec::new();
        for key in ordered_keys {
            let Some(courses) = groups.get(&key) else {
                continue;
            };
            let label = match key {
                Some(term) => term.label(),
                None => "Other".to_owned(),
            };
            let is_current = key == Some(current_term);
            let collapsed = query.is_empty() && self.collapsed_years.contains(&key);
            rows.push(SidebarRow::YearGroup {
                key,
                label,
                count: courses.len(),
                is_current,
                collapsed,
            });
            if !collapsed {
                for course in courses {
                    rows.push(SidebarRow::Course((*course).clone()));
                }
            }
        }
        rows
    }

    fn restore_course_selection(&mut self, previous_id: Option<u64>) {
        if !self.initialized_year_folds {
            self.init_year_folds();
            self.clamp_selections();
            return;
        }
        let rows = self.sidebar_rows();
        if let Some(prev_id) = previous_id
            && let Some(pos) = rows
                .iter()
                .position(|row| matches!(row, SidebarRow::Course(c) if c.id == prev_id))
        {
            self.selected_course.select(Some(pos));
            self.active_course_id = Some(prev_id);
            self.clamp_selections();
            return;
        }
        if let Some((pos, id)) = rows.iter().enumerate().find_map(|(i, row)| match row {
            SidebarRow::Course(c) => Some((i, c.id)),
            SidebarRow::YearGroup { .. } => None,
        }) {
            self.selected_course.select(Some(pos));
            self.active_course_id = Some(id);
        }
        self.clamp_selections();
        self.on_course_changed();
    }

    fn is_loading_active_course(&self) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        if live.loading_courses_list && self.courses.is_empty() {
            return true;
        }
        self.active_course_id()
            .is_some_and(|id| live.loading_sections.contains(&id))
    }

    fn active_course(&self) -> Option<&Course> {
        let id = self.active_course_id?;
        self.courses.iter().find(|c| c.id == id)
    }

    fn active_course_id(&self) -> Option<u64> {
        self.active_course_id
    }

    fn apply_initial_week_fold(&mut self) {
        let Some(course) = self.active_course().cloned() else {
            return;
        };
        if self.initialized_fold_courses.contains(&course.id) {
            return;
        }
        let Some(sections) = self.sections.get(&course.id) else {
            return;
        };
        if sections.is_empty() {
            return;
        }
        self.initialized_fold_courses.insert(course.id);

        let today = CivilDate::today_utc();
        let current_ids: Vec<u64> = sections
            .iter()
            .filter(|section| {
                dates::is_current_week_section(
                    course.format.as_deref(),
                    course.startdate,
                    section.section_num,
                    &section.name,
                    today,
                )
            })
            .map(|section| section.id)
            .collect();

        if current_ids.is_empty() {
            for section in sections {
                self.collapsed_sections.insert(section.id);
            }
            return;
        }

        for section in sections {
            if current_ids.contains(&section.id) {
                self.collapsed_sections.remove(&section.id);
            } else {
                self.collapsed_sections.insert(section.id);
            }
        }

        // Jump selection to the first current-week section so it is immediately in focus.
        let first_current = current_ids[0];
        let rows = self.outline_rows();
        if let Some(pos) = rows.iter().position(|row| {
            matches!(row, OutlineRow::Section { section_id, .. } if *section_id == first_current)
        }) {
            self.selected_row.select(Some(pos));
        }
    }

    fn outline_rows(&self) -> Vec<OutlineRow> {
        let Some(course) = self.active_course() else {
            return Vec::new();
        };
        let Some(sections) = self.sections.get(&course.id) else {
            return Vec::new();
        };

        let today = CivilDate::today_utc();
        let query = if self.focus == Focus::Content {
            self.filter_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };

        let mut rows = Vec::new();
        for section in sections {
            let matching_modules: Vec<&Module> = if query.is_empty() {
                section.modules.iter().collect()
            } else {
                section
                    .modules
                    .iter()
                    .filter(|module| {
                        module.name.to_ascii_lowercase().contains(&query)
                            || module
                                .description
                                .as_deref()
                                .is_some_and(|d| d.to_ascii_lowercase().contains(&query))
                    })
                    .collect()
            };

            let local_entries = self.local_state.local_entries(section.id);
            let matching_locals: Vec<&LocalEntry> = if query.is_empty() {
                local_entries.iter().collect()
            } else {
                local_entries
                    .iter()
                    .filter(|entry| {
                        entry.name.to_ascii_lowercase().contains(&query)
                            || entry.path.to_ascii_lowercase().contains(&query)
                    })
                    .collect()
            };

            let section_matches = query.is_empty()
                || section.name.to_ascii_lowercase().contains(&query)
                || section.summary.to_ascii_lowercase().contains(&query);
            if !section_matches && matching_modules.is_empty() && matching_locals.is_empty() {
                continue;
            }

            let mut item_ids: Vec<u64> = section.modules.iter().map(|m| m.id).collect();
            item_ids.extend(local_entries.iter().map(|e| e.id));
            let done_count = self.local_state.done_count(&item_ids);
            let section_done = self.local_state.is_section_done(section.id, &item_ids);
            let is_current_week = dates::is_current_week_section(
                course.format.as_deref(),
                course.startdate,
                section.section_num,
                &section.name,
                today,
            );

            let collapsed = query.is_empty() && self.collapsed_sections.contains(&section.id);
            rows.push(OutlineRow::Section {
                section_id: section.id,
                name: section.name.clone(),
                summary: section.summary.clone(),
                module_count: item_ids.len(),
                done_count,
                done: section_done,
                score: self.local_state.section_score(section.id),
                is_current_week,
                collapsed,
            });

            if !collapsed {
                let modules_to_show = if !query.is_empty() && !matching_modules.is_empty() {
                    matching_modules
                } else if query.is_empty() || section_matches {
                    section.modules.iter().collect()
                } else {
                    Vec::new()
                };
                for module in modules_to_show {
                    let module_done = self.local_state.is_module_done(module.id);
                    rows.push(OutlineRow::Module {
                        section_id: section.id,
                        section_name: section.name.clone(),
                        module: module.clone(),
                        done: module_done,
                    });
                }
                let locals_to_show = if !query.is_empty() && !matching_locals.is_empty() {
                    matching_locals
                } else if query.is_empty() || section_matches {
                    local_entries.iter().collect()
                } else {
                    Vec::new()
                };
                for entry in locals_to_show {
                    let entry_done = self.local_state.is_module_done(entry.id);
                    rows.push(OutlineRow::LocalFile {
                        section_id: section.id,
                        section_name: section.name.clone(),
                        entry: entry.clone(),
                        done: entry_done,
                    });
                }
            }
        }
        rows
    }

    fn clamp_selections(&mut self) {
        let sidebar_rows = self.sidebar_rows();
        if sidebar_rows.is_empty() {
            self.selected_course.select(None);
        } else {
            let current = self.selected_course.selected().unwrap_or(0);
            let clamped = current.min(sidebar_rows.len() - 1);
            self.selected_course.select(Some(clamped));
            if let Some(SidebarRow::Course(c)) = sidebar_rows.get(clamped) {
                self.active_course_id = Some(c.id);
            }
        }

        let row_count = self.outline_rows().len();
        if row_count == 0 {
            self.selected_row.select(None);
        } else {
            let current = self.selected_row.selected().unwrap_or(0);
            self.selected_row.select(Some(current.min(row_count - 1)));
        }
    }

    fn on_course_changed(&mut self) {
        self.view = ContentView::Outline;
        self.selected_row = ListState::default();
        self.apply_initial_week_fold();
        if self.selected_row.selected().is_none() && !self.outline_rows().is_empty() {
            self.selected_row.select(Some(0));
        }
        if let Some(course_id) = self.active_course_id() {
            self.request_sections_refresh(course_id, false);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return;
        }

        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
            ) {
                self.show_help = false;
            }
            return;
        }

        if self.deadlines_modal.is_some() {
            self.handle_deadlines_key(key);
            return;
        }

        if self.theme_picker.is_some() {
            self.handle_theme_picker_key(key);
            return;
        }

        if self.link_picker.is_some() {
            self.handle_link_picker_key(key);
            return;
        }

        if self.add_local_modal.is_some() {
            self.handle_add_local_key(key);
            return;
        }

        if self.settings.is_some() {
            let course_id = self.active_course_id();
            let action = self.settings.as_mut().expect("settings present").key(
                key,
                &mut self.config,
                course_id,
            );
            match action {
                SettingsAction::Close => self.settings = None,
                SettingsAction::Updated => {
                    self.status = "Settings updated".into();
                }
                SettingsAction::None => {}
            }
            return;
        }

        if self.filter_active {
            match key.code {
                KeyCode::Esc => {
                    self.filter_active = false;
                    self.filter_query.clear();
                    self.clamp_selections();
                }
                KeyCode::Enter => {
                    self.filter_active = false;
                    if self.focus == Focus::Courses {
                        let rows = self.sidebar_rows();
                        if let Some((idx, id)) =
                            rows.iter().enumerate().find_map(|(i, row)| match row {
                                SidebarRow::Course(c) => Some((i, c.id)),
                                SidebarRow::YearGroup { .. } => None,
                            })
                        {
                            self.selected_course.select(Some(idx));
                            if self.active_course_id != Some(id) {
                                self.active_course_id = Some(id);
                                self.on_course_changed();
                            }
                        }
                    }
                }
                KeyCode::Up => {
                    if self.focus == Focus::Content {
                        self.filter_active = false;
                        self.handle_content_key(key);
                    }
                }
                KeyCode::Down => {
                    self.filter_active = false;
                    if self.focus == Focus::Content {
                        self.handle_content_key(key);
                    } else if let Some(SidebarRow::Course(c)) = self
                        .selected_course
                        .selected()
                        .and_then(|idx| self.sidebar_rows().get(idx).cloned())
                        && self.active_course_id != Some(c.id)
                    {
                        self.active_course_id = Some(c.id);
                        self.on_course_changed();
                    }
                }
                KeyCode::Backspace => {
                    self.filter_query.pop();
                    self.clamp_selections();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_query.clear();
                    self.clamp_selections();
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_query.push(ch);
                    self.clamp_selections();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                return;
            }
            KeyCode::Char('t') => {
                self.settings = Some(Settings::new());
                return;
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return;
            }
            KeyCode::Char('u') => {
                self.open_deadlines_modal();
                return;
            }
            KeyCode::Char('r') => {
                if self.live.is_some() {
                    self.status = "Refreshing...".into();
                    self.request_courses_refresh();
                    if let Some(course_id) = self.active_course_id() {
                        self.request_sections_refresh(course_id, true);
                    }
                } else {
                    self.status = "Offline demo mode — nothing to refresh".into();
                }
                return;
            }
            KeyCode::Char('H') => {
                let prev_id = self.active_course_id();
                self.show_hidden = !self.show_hidden;
                self.restore_course_selection(prev_id);
                self.status = if self.show_hidden {
                    "Showing hidden courses".into()
                } else {
                    "Hiding archived courses".into()
                };
                return;
            }
            KeyCode::Char('/') => {
                if matches!(self.view, ContentView::Outline) {
                    self.filter_active = true;
                    return;
                }
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Courses => Focus::Content,
                    Focus::Content => Focus::Courses,
                };
                self.clamp_selections();
                return;
            }
            _ => {}
        }

        match self.focus {
            Focus::Courses => self.handle_courses_key(key),
            Focus::Content => self.handle_content_key(key),
        }
    }

    fn handle_courses_key(&mut self, key: KeyEvent) {
        let rows = self.sidebar_rows();
        let count = rows.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                let prev = self.selected_course.selected().unwrap_or(0);
                if count == 0 || prev == 0 {
                    self.filter_active = true;
                } else {
                    let next = prev - 1;
                    self.selected_course.select(Some(next));
                    if let Some(SidebarRow::Course(c)) = rows.get(next)
                        && self.active_course_id != Some(c.id)
                    {
                        self.active_course_id = Some(c.id);
                        self.on_course_changed();
                    }
                }
            }
            KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                let prev = self.selected_course.selected().unwrap_or(0);
                let next = (prev + 1).min(count - 1);
                if next != prev {
                    self.selected_course.select(Some(next));
                    if let Some(SidebarRow::Course(c)) = rows.get(next)
                        && self.active_course_id != Some(c.id)
                    {
                        self.active_course_id = Some(c.id);
                        self.on_course_changed();
                    }
                }
            }
            KeyCode::Char(' ') if count > 0 => {
                if let Some(SidebarRow::YearGroup { key, .. }) = self
                    .selected_course
                    .selected()
                    .and_then(|idx| rows.get(idx))
                {
                    if !self.collapsed_years.remove(key) {
                        self.collapsed_years.insert(*key);
                    }
                    self.clamp_selections();
                }
            }
            KeyCode::Char('z') => {
                for row in &rows {
                    if let SidebarRow::YearGroup { key, .. } = row {
                        self.collapsed_years.insert(*key);
                    }
                }
                self.clamp_selections();
            }
            KeyCode::Char('Z') => {
                self.collapsed_years.clear();
                self.clamp_selections();
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter if count > 0 => {
                if let Some(row) = self
                    .selected_course
                    .selected()
                    .and_then(|idx| rows.get(idx))
                {
                    match row {
                        SidebarRow::YearGroup { key, .. } => {
                            if !self.collapsed_years.remove(key) {
                                self.collapsed_years.insert(*key);
                            }
                            self.clamp_selections();
                        }
                        SidebarRow::Course(c) => {
                            if self.active_course_id != Some(c.id) {
                                self.active_course_id = Some(c.id);
                                self.on_course_changed();
                            }
                            self.focus = Focus::Content;
                            self.clamp_selections();
                        }
                    }
                }
            }
            KeyCode::Esc if !self.filter_query.is_empty() => {
                self.filter_query.clear();
                self.clamp_selections();
            }
            _ => {}
        }
    }

    fn handle_deadlines_key(&mut self, key: KeyEvent) {
        let Some(modal) = &mut self.deadlines_modal else {
            return;
        };
        let count = modal.items.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('u') | KeyCode::Char('q') => {
                self.deadlines_modal = None;
            }
            KeyCode::Up | KeyCode::Char('k') if count > 0 => {
                let next = modal.selected.selected().unwrap_or(0).saturating_sub(1);
                modal.selected.select(Some(next));
            }
            KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                let next = (modal.selected.selected().unwrap_or(0) + 1).min(count - 1);
                modal.selected.select(Some(next));
            }
            KeyCode::Enter if count > 0 => {
                if let Some(item) = modal
                    .selected
                    .selected()
                    .and_then(|idx| modal.items.get(idx))
                    .cloned()
                {
                    self.deadlines_modal = None;
                    self.jump_to_assignment(item);
                }
            }
            _ => {}
        }
    }

    fn jump_to_assignment(&mut self, item: DeadlineItem) {
        let today = CivilDate::today_utc();
        if let Some(course) = self.courses.iter().find(|c| c.id == item.course_id) {
            let term = dates::detect_course_term(
                &course.fullname,
                &course.shortname,
                course.startdate,
                course.enddate,
                today,
            );
            self.collapsed_years.remove(&term);
        }
        self.active_course_id = Some(item.course_id);
        let rows = self.sidebar_rows();
        if let Some(pos) = rows
            .iter()
            .position(|r| matches!(r, SidebarRow::Course(c) if c.id == item.course_id))
        {
            self.selected_course.select(Some(pos));
        }
        self.focus = Focus::Content;

        let (section_id, section_name, module) = self
            .sections
            .get(&item.course_id)
            .and_then(|sections| {
                sections.iter().find_map(|s| {
                    s.modules
                        .iter()
                        .find(|m| m.id == item.cmid)
                        .map(|m| (s.id, s.name.clone(), m.clone()))
                })
            })
            .unwrap_or_else(|| {
                (
                    0,
                    item.course_shortname.clone(),
                    Module {
                        id: item.cmid,
                        instance: Some(item.details.id),
                        name: item.name.clone(),
                        kind: ModuleKind::Assign,
                        description: Some(item.details.intro.clone()),
                        url: None,
                        contents: item.details.intro_attachments.clone(),
                        page_content: None,
                    },
                )
            });

        self.assignments.insert(module.id, item.details);
        let loading = self.live.is_some();
        self.view = ContentView::AssignmentView {
            section_id,
            section_name,
            module: module.clone(),
            scroll: 0,
            selected_file: 0,
            loading,
        };
        if loading {
            self.request_assignment_details(item.course_id, &module);
        }
    }

    fn handle_theme_picker_key(&mut self, key: KeyEvent) {
        let Some(picker) = &mut self.theme_picker else {
            return;
        };
        let count = Theme::CHOICES.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                let next = picker.selected.selected().unwrap_or(0).saturating_sub(1);
                picker.selected.select(Some(next));
                self.config.theme = Theme::CHOICES[next];
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let next = (picker.selected.selected().unwrap_or(0) + 1).min(count - 1);
                picker.selected.select(Some(next));
                self.config.theme = Theme::CHOICES[next];
            }
            KeyCode::Enter | KeyCode::Esc => {
                let chosen = Theme::CHOICES[picker.selected.selected().unwrap_or(0)];
                self.config.theme = chosen;
                self.config.theme_configured = true;
                self.theme_picker = None;
                if !self.is_demo
                    && let Err(err) = self.config.save()
                {
                    self.status = format!("Theme set to {} (save failed: {err})", chosen.name());
                } else {
                    self.status =
                        format!("Theme set to {} (press t anytime to change)", chosen.name());
                }
            }
            _ => {}
        }
    }

    fn open_links(&mut self, section_id: u64, section_name: String, links: Vec<TextLink>) {
        match links.as_slice() {
            [] => self.status = "No links found here".into(),
            [single] if !moodle::is_file_url(&single.url) => {
                let link = single.clone();
                self.open_external_url(&link.url, &link.label);
            }
            _ => {
                let mut selected = ListState::default();
                selected.select(Some(0));
                self.link_picker = Some(LinkPickerModal {
                    section_id,
                    section_name,
                    links,
                    selected,
                    marked: BTreeSet::new(),
                });
            }
        }
    }

    fn open_single_link(
        &mut self,
        section_id: u64,
        section_name: String,
        url: String,
        label: String,
    ) {
        self.open_links(section_id, section_name, vec![TextLink { label, url }]);
    }

    fn download_link_file(
        &mut self,
        section_id: u64,
        section_name: String,
        url: String,
        label: String,
    ) {
        let filename = moodle::filename_from_url(&url);
        let file = ModuleFile {
            filename,
            filepath: String::new(),
            filesize: 0,
            fileurl: url,
            timemodified: None,
            mimetype: None,
        };
        let module = Module {
            id: 0,
            instance: None,
            name: label,
            kind: ModuleKind::Resource,
            description: None,
            url: None,
            contents: vec![file],
            page_content: None,
        };
        self.open_or_download_file(section_id, section_name, module, 0, OpenAfter::None);
    }

    fn open_external_url(&mut self, url: &str, label: &str) {
        let target = match &self.live {
            Some(live) => live.client.browser_url(url),
            None => url.to_owned(),
        };
        match downloads::open_with_xdg(&target) {
            Ok(()) => self.status = format!("Opened {label}"),
            Err(err) => self.status = format!("xdg-open failed: {err}"),
        }
    }

    fn handle_link_picker_key(&mut self, key: KeyEvent) {
        let Some((section_id, section_name)) = self
            .link_picker
            .as_ref()
            .map(|picker| (picker.section_id, picker.section_name.clone()))
        else {
            return;
        };
        let Some(picker) = &mut self.link_picker else {
            return;
        };
        let count = picker.links.len();
        let mut open_link: Option<TextLink> = None;
        let mut download_links: Vec<TextLink> = Vec::new();
        let mut notice: Option<String> = None;
        let mut return_early = false;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => {
                self.link_picker = None;
                return;
            }
            KeyCode::Up | KeyCode::Char('k') if count > 0 => {
                let next = picker.selected.selected().unwrap_or(0).saturating_sub(1);
                picker.selected.select(Some(next));
                return;
            }
            KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                let next = (picker.selected.selected().unwrap_or(0) + 1).min(count - 1);
                picker.selected.select(Some(next));
                return;
            }
            KeyCode::Char(' ') if count > 0 => {
                let selected = picker.selected.selected().and_then(|idx| {
                    picker
                        .links
                        .get(idx)
                        .map(|link| (idx, moodle::is_file_url(&link.url)))
                });
                if let Some((idx, is_file)) = selected {
                    if is_file {
                        if !picker.marked.insert(idx) {
                            picker.marked.remove(&idx);
                        }
                    } else {
                        notice = Some("Only file links can be selected for download".into());
                    }
                }
                return_early = true;
            }
            KeyCode::Char('a') if count > 0 => {
                let file_indices: Vec<usize> = picker
                    .links
                    .iter()
                    .enumerate()
                    .filter(|(_, link)| moodle::is_file_url(&link.url))
                    .map(|(idx, _)| idx)
                    .collect();
                if file_indices.is_empty() {
                    notice = Some("No file links here".into());
                } else if file_indices.iter().all(|idx| picker.marked.contains(idx)) {
                    picker.marked.clear();
                } else {
                    picker.marked.extend(file_indices);
                }
                return_early = true;
            }
            KeyCode::Char(ch @ '1'..='9') => {
                let idx = (ch as usize) - ('1' as usize);
                open_link = picker.links.get(idx).cloned();
            }
            KeyCode::Enter if count > 0 => {
                open_link = picker
                    .selected
                    .selected()
                    .and_then(|idx| picker.links.get(idx))
                    .cloned();
            }
            KeyCode::Char('d') if count > 0 => {
                if !picker.marked.is_empty() {
                    download_links = picker
                        .marked
                        .iter()
                        .filter_map(|idx| picker.links.get(*idx).cloned())
                        .collect();
                } else if let Some(link) = picker
                    .selected
                    .selected()
                    .and_then(|idx| picker.links.get(idx))
                    .cloned()
                {
                    if moodle::is_file_url(&link.url) {
                        download_links.push(link);
                    } else {
                        notice = Some("Selected entry is a link, not a file".into());
                    }
                }
            }
            KeyCode::Char('D') if count > 0 => {
                download_links = picker
                    .links
                    .iter()
                    .filter(|link| moodle::is_file_url(&link.url))
                    .cloned()
                    .collect();
                if download_links.is_empty() {
                    notice = Some("No file links here".into());
                }
            }
            _ => {}
        }
        if return_early {
            if let Some(notice) = notice {
                self.status = notice;
            }
            return;
        }
        if !download_links.is_empty() {
            self.link_picker = None;
            for link in download_links {
                self.download_link_file(section_id, section_name.clone(), link.url, link.label);
            }
        } else if let Some(link) = open_link {
            self.link_picker = None;
            self.open_external_url(&link.url, &link.label);
        } else if let Some(notice) = notice {
            self.status = notice;
        }
    }

    fn handle_add_local_key(&mut self, key: KeyEvent) {
        let Some(modal) = &mut self.add_local_modal else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.add_local_modal = None;
            }
            KeyCode::Tab => {
                if !matches!(modal.mode, LocalModalMode::SetMarks { .. }) {
                    complete_local_path(&mut modal.input, &mut modal.hint);
                }
            }
            KeyCode::Backspace => {
                modal.input.pop();
                modal.hint.clear();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                modal.input.clear();
                modal.hint.clear();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                modal.input.push(ch);
                modal.hint.clear();
            }
            KeyCode::Enter => {
                let raw = modal.input.trim().to_owned();
                match &modal.mode {
                    LocalModalMode::AttachFile { section_id, .. } => {
                        if raw.is_empty() {
                            modal.hint = "Enter a file path (Tab completes paths)".into();
                            return;
                        }
                        let expanded = paths::expand_tilde(&raw);
                        if expanded.is_dir() {
                            if !modal.input.ends_with('/') {
                                modal.input.push('/');
                            }
                            complete_local_path(&mut modal.input, &mut modal.hint);
                            return;
                        }
                        let section_id = *section_id;
                        let entry = self.local_state.add_local_entry(section_id, &raw, None);
                        self.collapsed_sections.remove(&section_id);
                        self.persist_local_state();
                        self.add_local_modal = None;
                        self.clamp_selections();
                        if let Some(pdf) = &entry.pdf_path {
                            let pdf_name = Path::new(pdf)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| pdf.clone());
                            self.status =
                                format!("Attached {} (+ linked {})", entry.name, pdf_name);
                        } else if state::is_typst_or_latex(&entry.path) {
                            self.status = format!(
                                "Attached {} (no sibling PDF — press p to link one)",
                                entry.name
                            );
                        } else {
                            self.status = format!("Attached local file: {}", entry.name);
                        }
                    }
                    LocalModalMode::AttachPdf {
                        section_id,
                        entry_id,
                        entry_name,
                        open_after,
                    } => {
                        let section_id = *section_id;
                        let entry_id = *entry_id;
                        let entry_name = entry_name.clone();
                        let open_after = *open_after;
                        if raw.is_empty() {
                            self.local_state.set_local_pdf(section_id, entry_id, None);
                            self.persist_local_state();
                            self.add_local_modal = None;
                            self.status = format!("Unlinked companion PDF for {entry_name}");
                            return;
                        }
                        let expanded = paths::expand_tilde(&raw);
                        if expanded.is_dir() {
                            if !modal.input.ends_with('/') {
                                modal.input.push('/');
                            }
                            complete_local_path(&mut modal.input, &mut modal.hint);
                            return;
                        }
                        self.local_state
                            .set_local_pdf(section_id, entry_id, Some(raw.clone()));
                        self.persist_local_state();
                        self.add_local_modal = None;
                        if open_after && expanded.is_file() {
                            match downloads::open_with_xdg(&expanded.to_string_lossy()) {
                                Ok(()) => self.status = format!("Linked & opened {raw}"),
                                Err(err) => {
                                    self.status = format!("Linked PDF, xdg-open failed: {err}")
                                }
                            }
                        } else {
                            self.status = format!("Linked PDF for {entry_name}: {raw}");
                        }
                    }
                    LocalModalMode::SetMarks {
                        section_id,
                        section_name,
                    } => {
                        let section_id = *section_id;
                        let section_name = section_name.clone();
                        if raw.is_empty() {
                            self.local_state.set_section_score(section_id, None);
                            self.persist_local_state();
                            self.add_local_modal = None;
                            self.status = format!("Cleared marks for {section_name}");
                            return;
                        }
                        let Some(score) = Score::parse(&raw) else {
                            modal.hint =
                                "Expected earned/max (e.g. 8/10 or 7.5/10), or empty to clear"
                                    .into();
                            return;
                        };
                        self.local_state.set_section_score(section_id, Some(score));
                        self.persist_local_state();
                        self.add_local_modal = None;
                        self.status = format!(
                            "Saved marks for {section_name}: {} pts",
                            score.format_short()
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_content_key(&mut self, key: KeyEvent) {
        if matches!(self.view, ContentView::ImagePreview { .. }) {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                    if let ContentView::ImagePreview {
                        section_id,
                        section_name,
                        module,
                        selected_file,
                        ..
                    } = std::mem::replace(&mut self.view, ContentView::Outline)
                        && let Some(module) = module
                    {
                        self.view = ContentView::Detail {
                            section_id,
                            section_name,
                            module,
                            scroll: 0,
                            selected_file,
                            loading_page: false,
                        };
                    }
                }
                KeyCode::Char('o') => {
                    if let ContentView::ImagePreview { image, .. } = &self.view {
                        match downloads::open_with_xdg(&image.path.to_string_lossy()) {
                            Ok(()) => self.status = format!("Opened {}", image.path.display()),
                            Err(err) => self.status = format!("xdg-open failed: {err}"),
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if matches!(self.view, ContentView::TextPreview { .. }) {
            let (section_id, section_name, local_entry_id, path, filename, content) =
                match &mut self.view {
                    ContentView::TextPreview {
                        section_id,
                        section_name,
                        local_entry_id,
                        scroll,
                        path,
                        filename,
                        content,
                        ..
                    } => match key.code {
                        KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                            if let ContentView::TextPreview {
                                section_id,
                                section_name,
                                module,
                                selected_file,
                                ..
                            } = std::mem::replace(&mut self.view, ContentView::Outline)
                                && let Some(module) = module
                            {
                                self.view = ContentView::Detail {
                                    section_id,
                                    section_name,
                                    module,
                                    scroll: 0,
                                    selected_file,
                                    loading_page: false,
                                };
                            }
                            return;
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            *scroll = scroll.saturating_sub(1);
                            return;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            *scroll = scroll.saturating_add(1);
                            return;
                        }
                        KeyCode::PageUp => {
                            *scroll = scroll.saturating_sub(12);
                            return;
                        }
                        KeyCode::PageDown => {
                            *scroll = scroll.saturating_add(12);
                            return;
                        }
                        _ => (
                            *section_id,
                            section_name.clone(),
                            *local_entry_id,
                            path.clone(),
                            filename.clone(),
                            content.clone(),
                        ),
                    },
                    _ => return,
                };

            match key.code {
                KeyCode::Char('g') | KeyCode::Enter => {
                    self.open_links(section_id, section_name, moodle::extract_links(&content));
                }
                KeyCode::Char('e') if !path.as_os_str().is_empty() => {
                    self.pending_editor = Some(path);
                }
                KeyCode::Char('c') => {
                    if let Some(entry_id) = local_entry_id {
                        self.compile_local_entry(section_id, entry_id);
                    }
                }
                KeyCode::Char('p') => {
                    if let Some(entry_id) = local_entry_id {
                        self.open_or_link_companion_pdf(section_id, entry_id, false);
                    }
                }
                KeyCode::Char('P') => {
                    if let Some(entry_id) = local_entry_id {
                        self.open_or_link_companion_pdf(section_id, entry_id, true);
                    }
                }
                KeyCode::Char('o') if !path.as_os_str().is_empty() => {
                    match downloads::open_with_xdg(&path.to_string_lossy()) {
                        Ok(()) => self.status = format!("Opened {filename}"),
                        Err(err) => self.status = format!("xdg-open failed: {err}"),
                    }
                }
                _ => {}
            }
            return;
        }

        if matches!(self.view, ContentView::ForumDiscussions { .. }) {
            let (module_id, section_id, section_name, module_name, url, selected_disc) =
                match &mut self.view {
                    ContentView::ForumDiscussions {
                        section_id,
                        section_name,
                        module,
                        selected,
                        ..
                    } => {
                        let discussions = self
                            .forum_discussions
                            .get(&module.id)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        match key.code {
                            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                                self.view = ContentView::Outline;
                                return;
                            }
                            KeyCode::Up | KeyCode::Char('k') if !discussions.is_empty() => {
                                let next = selected.selected().unwrap_or(0).saturating_sub(1);
                                selected.select(Some(next));
                                return;
                            }
                            KeyCode::Down | KeyCode::Char('j') if !discussions.is_empty() => {
                                let next = (selected.selected().unwrap_or(0) + 1)
                                    .min(discussions.len() - 1);
                                selected.select(Some(next));
                                return;
                            }
                            _ => (
                                module.id,
                                *section_id,
                                section_name.clone(),
                                module.name.clone(),
                                module.url.clone(),
                                selected
                                    .selected()
                                    .and_then(|idx| discussions.get(idx))
                                    .cloned(),
                            ),
                        }
                    }
                    _ => return,
                };

            match key.code {
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                    if let Some(disc) = selected_disc {
                        let (section_id, section_name, module) = match &self.view {
                            ContentView::ForumDiscussions {
                                section_id,
                                section_name,
                                module,
                                ..
                            } => (*section_id, section_name.clone(), module.clone()),
                            _ => return,
                        };
                        let has_cached = self.discussion_posts.contains_key(&disc.id);
                        let loading = !has_cached && self.live.is_some();
                        let disc_id = disc.id;
                        let subject = disc.subject.clone();
                        self.view = ContentView::ForumThread {
                            section_id,
                            section_name,
                            module,
                            discussion: disc,
                            scroll: 0,
                            selected_attachment: 0,
                            loading,
                        };
                        if loading {
                            self.request_discussion_posts(disc_id, &subject);
                        }
                    }
                }
                KeyCode::Char('o') => {
                    if let Some(u) = url {
                        self.open_external_url(&u, &module_name);
                    }
                }
                KeyCode::Char('r') => {
                    if let ContentView::ForumDiscussions {
                        module, loading, ..
                    } = &mut self.view
                        && module.id == module_id
                    {
                        let m = module.clone();
                        *loading = true;
                        self.request_forum_discussions(&m);
                    }
                }
                _ => {}
            }
            return;
        }

        if matches!(self.view, ContentView::ForumThread { .. }) {
            let attachments: Vec<ModuleFile> = match &self.view {
                ContentView::ForumThread { discussion, .. } => self
                    .discussion_posts
                    .get(&discussion.id)
                    .map(|posts| {
                        posts
                            .iter()
                            .flat_map(|p| p.attachments.iter().cloned())
                            .collect()
                    })
                    .unwrap_or_else(|| discussion.attachments.clone()),
                _ => Vec::new(),
            };
            let (section_id, section_name, module, selected_attachment) = match &mut self.view {
                ContentView::ForumThread {
                    section_id,
                    section_name,
                    module,
                    scroll,
                    selected_attachment,
                    ..
                } => match key.code {
                    KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                        let sec_id = *section_id;
                        let sec_name = section_name.clone();
                        let m = module.clone();
                        let mut sel = ListState::default();
                        if self
                            .forum_discussions
                            .get(&m.id)
                            .is_some_and(|d| !d.is_empty())
                        {
                            sel.select(Some(0));
                        }
                        self.view = ContentView::ForumDiscussions {
                            section_id: sec_id,
                            section_name: sec_name,
                            module: m,
                            selected: sel,
                            loading: false,
                        };
                        return;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *scroll = scroll.saturating_add(1);
                        return;
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(10);
                        return;
                    }
                    KeyCode::PageDown => {
                        *scroll = scroll.saturating_add(10);
                        return;
                    }
                    KeyCode::Char('[') if !attachments.is_empty() => {
                        *selected_attachment = selected_attachment.saturating_sub(1);
                        return;
                    }
                    KeyCode::Char(']') if !attachments.is_empty() => {
                        *selected_attachment =
                            (*selected_attachment + 1).min(attachments.len() - 1);
                        return;
                    }
                    _ => (
                        *section_id,
                        section_name.clone(),
                        module.clone(),
                        *selected_attachment,
                    ),
                },
                _ => return,
            };

            if key.code == KeyCode::Char('g') {
                let mut combined = String::new();
                if let ContentView::ForumThread { discussion, .. } = &self.view {
                    if let Some(posts) = self.discussion_posts.get(&discussion.id) {
                        for p in posts {
                            combined.push_str(&p.message);
                            combined.push('\n');
                        }
                    } else {
                        combined.push_str(&discussion.message);
                    }
                }
                self.open_links(
                    section_id,
                    section_name.clone(),
                    moodle::extract_links(&combined),
                );
                return;
            }

            if matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char('d') | KeyCode::Char('o')
            ) && let Some(file) = attachments.get(selected_attachment)
            {
                let mut synthetic = module;
                synthetic.contents = attachments.clone();
                let mode = match key.code {
                    KeyCode::Char('d') => OpenAfter::None,
                    KeyCode::Char('o') => OpenAfter::XdgOpen,
                    _ => Self::preferred_open_mode(file),
                };
                self.open_or_download_file(
                    section_id,
                    section_name,
                    synthetic,
                    selected_attachment,
                    mode,
                );
            }
            return;
        }

        if matches!(self.view, ContentView::AssignmentView { .. }) {
            let all_files: Vec<ModuleFile> = match &self.view {
                ContentView::AssignmentView { module, .. } => {
                    if let Some(details) = self.assignments.get(&module.id) {
                        let mut f = details.intro_attachments.clone();
                        f.extend(details.submission_files.iter().cloned());
                        f
                    } else {
                        module.contents.clone()
                    }
                }
                _ => Vec::new(),
            };
            let (section_id, section_name, module, selected_file) = match &mut self.view {
                ContentView::AssignmentView {
                    section_id,
                    section_name,
                    module,
                    scroll,
                    selected_file,
                    ..
                } => match key.code {
                    KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                        self.view = ContentView::Outline;
                        return;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if all_files.len() > 1 && *selected_file > 0 {
                            *selected_file -= 1;
                        } else {
                            *scroll = scroll.saturating_sub(1);
                        }
                        return;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if all_files.len() > 1 && *selected_file + 1 < all_files.len() {
                            *selected_file += 1;
                        } else {
                            *scroll = scroll.saturating_add(1);
                        }
                        return;
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(10);
                        return;
                    }
                    KeyCode::PageDown => {
                        *scroll = scroll.saturating_add(10);
                        return;
                    }
                    _ => (
                        *section_id,
                        section_name.clone(),
                        module.clone(),
                        *selected_file,
                    ),
                },
                _ => return,
            };

            match key.code {
                KeyCode::Char('g') => {
                    let text = self
                        .assignments
                        .get(&module.id)
                        .map(|d| d.intro.as_str())
                        .or(module.description.as_deref())
                        .unwrap_or_default();
                    self.open_links(
                        section_id,
                        section_name.clone(),
                        moodle::extract_links(text),
                    );
                }
                KeyCode::Char('x') => {
                    self.toggle_module_done(section_id, module.id, &module.name);
                }
                KeyCode::Enter => {
                    if let Some(file) = all_files.get(selected_file) {
                        let mut synthetic = module;
                        synthetic.contents = all_files.clone();
                        let mode = Self::preferred_open_mode(file);
                        self.open_or_download_file(
                            section_id,
                            section_name,
                            synthetic,
                            selected_file,
                            mode,
                        );
                    } else if let Some(url) = &module.url {
                        let label = module.name.clone();
                        self.open_single_link(section_id, section_name.clone(), url.clone(), label);
                    }
                }
                KeyCode::Char('o') => {
                    if all_files.get(selected_file).is_some() {
                        let mut synthetic = module;
                        synthetic.contents = all_files.clone();
                        self.open_or_download_file(
                            section_id,
                            section_name,
                            synthetic,
                            selected_file,
                            OpenAfter::XdgOpen,
                        );
                    } else if let Some(url) = &module.url {
                        self.open_external_url(url, &module.name);
                    }
                }
                KeyCode::Char('d') => {
                    if all_files.get(selected_file).is_some() {
                        let mut synthetic = module;
                        synthetic.contents = all_files.clone();
                        self.open_or_download_file(
                            section_id,
                            section_name,
                            synthetic,
                            selected_file,
                            OpenAfter::None,
                        );
                    }
                }
                KeyCode::Char('D') => {
                    let jobs: Vec<(String, ModuleFile)> = all_files
                        .into_iter()
                        .map(|f| (section_name.clone(), f))
                        .collect();
                    self.download_batch(jobs, module.name);
                }
                _ => {}
            }
            return;
        }

        if matches!(self.view, ContentView::Detail { .. }) {
            let (section_id, section_name, module, selected_file) = match &mut self.view {
                ContentView::Detail {
                    section_id,
                    section_name,
                    module,
                    scroll,
                    selected_file,
                    ..
                } => {
                    let file_count = module.contents.len();
                    match key.code {
                        KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                            self.view = ContentView::Outline;
                            return;
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if file_count > 1 && *selected_file > 0 {
                                *selected_file -= 1;
                            } else {
                                *scroll = scroll.saturating_sub(1);
                            }
                            return;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if file_count > 1 && *selected_file + 1 < file_count {
                                *selected_file += 1;
                            } else {
                                *scroll = scroll.saturating_add(1);
                            }
                            return;
                        }
                        KeyCode::PageUp => {
                            *scroll = scroll.saturating_sub(10);
                            return;
                        }
                        KeyCode::PageDown => {
                            *scroll = scroll.saturating_add(10);
                            return;
                        }
                        _ => (
                            *section_id,
                            section_name.clone(),
                            module.clone(),
                            *selected_file,
                        ),
                    }
                }
                _ => return,
            };

            match key.code {
                KeyCode::Char('g') => {
                    let mut text = String::new();
                    if let Some(d) = &module.description {
                        text.push_str(d);
                        text.push('\n');
                    }
                    if let Some(p) = &module.page_content {
                        text.push_str(p);
                    }
                    self.open_links(
                        section_id,
                        section_name.clone(),
                        moodle::extract_links(&text),
                    );
                }
                KeyCode::Char('x') => {
                    self.toggle_module_done(section_id, module.id, &module.name);
                }
                KeyCode::Enter => {
                    if let Some(file) = module.contents.get(selected_file) {
                        let mode = Self::preferred_open_mode(file);
                        self.open_or_download_file(
                            section_id,
                            section_name,
                            module,
                            selected_file,
                            mode,
                        );
                    } else if let Some(url) = &module.url {
                        let label = module.name.clone();
                        self.open_single_link(section_id, section_name.clone(), url.clone(), label);
                    }
                }
                KeyCode::Char('o') => {
                    if module.contents.get(selected_file).is_some() {
                        self.open_or_download_file(
                            section_id,
                            section_name,
                            module,
                            selected_file,
                            OpenAfter::XdgOpen,
                        );
                    } else if let Some(url) = &module.url {
                        self.open_external_url(url, &module.name);
                    }
                }
                KeyCode::Char('d') => {
                    if module.contents.get(selected_file).is_some() {
                        self.open_or_download_file(
                            section_id,
                            section_name,
                            module,
                            selected_file,
                            OpenAfter::None,
                        );
                    }
                }
                KeyCode::Char('D') => {
                    let jobs: Vec<(String, ModuleFile)> = module
                        .contents
                        .iter()
                        .cloned()
                        .map(|f| (section_name.clone(), f))
                        .collect();
                    self.download_batch(jobs, module.name);
                }
                _ => {}
            }
            return;
        }

        let rows = self.outline_rows();
        let count = rows.len();

        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                self.focus = Focus::Courses;
            }
            KeyCode::Esc => {
                if !self.filter_query.is_empty() {
                    self.filter_query.clear();
                    self.clamp_selections();
                } else {
                    self.focus = Focus::Courses;
                }
            }
            KeyCode::Up | KeyCode::Char('k') if count > 0 => {
                let next = self.selected_row.selected().unwrap_or(0).saturating_sub(1);
                self.selected_row.select(Some(next));
            }
            KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                let next = (self.selected_row.selected().unwrap_or(0) + 1).min(count - 1);
                self.selected_row.select(Some(next));
            }
            KeyCode::Char(' ') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    match row {
                        OutlineRow::Section {
                            section_id,
                            module_count,
                            ..
                        } => {
                            if *module_count > 0 {
                                self.toggle_section(*section_id);
                            }
                        }
                        OutlineRow::Module { section_id, .. }
                        | OutlineRow::LocalFile { section_id, .. } => {
                            self.toggle_section(*section_id);
                        }
                    }
                }
            }
            KeyCode::Char('i') if count > 0 => {
                if let Some(OutlineRow::Section {
                    section_id,
                    name,
                    summary,
                    ..
                }) = self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    if summary.trim().is_empty() {
                        self.status = "No description for this section".into();
                    } else {
                        self.view = ContentView::TextPreview {
                            section_id: *section_id,
                            section_name: name.clone(),
                            module: None,
                            local_entry_id: None,
                            selected_file: 0,
                            filename: name.clone(),
                            path: PathBuf::new(),
                            content: summary.clone(),
                            scroll: 0,
                        };
                    }
                }
            }
            KeyCode::Char('m') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    let (section_id, section_name) = match row {
                        OutlineRow::Section {
                            section_id, name, ..
                        } => (*section_id, name.clone()),
                        OutlineRow::Module {
                            section_id,
                            section_name,
                            ..
                        }
                        | OutlineRow::LocalFile {
                            section_id,
                            section_name,
                            ..
                        } => (*section_id, section_name.clone()),
                    };
                    let initial = self
                        .local_state
                        .section_score(section_id)
                        .map(Score::format_short)
                        .unwrap_or_default();
                    self.add_local_modal = Some(AddLocalModal {
                        mode: LocalModalMode::SetMarks {
                            section_id,
                            section_name,
                        },
                        input: initial,
                        hint: "Format: earned/max (e.g. 8/10 or 7.5/10), leave empty to clear"
                            .into(),
                    });
                }
            }
            KeyCode::Char('a') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    let (section_id, section_name) = match row {
                        OutlineRow::Section {
                            section_id, name, ..
                        } => (*section_id, name.clone()),
                        OutlineRow::Module {
                            section_id,
                            section_name,
                            ..
                        }
                        | OutlineRow::LocalFile {
                            section_id,
                            section_name,
                            ..
                        } => (*section_id, section_name.clone()),
                    };
                    let initial = self
                        .local_state
                        .last_local_dir
                        .clone()
                        .unwrap_or_else(|| "~/".into());
                    self.add_local_modal = Some(AddLocalModal {
                        mode: LocalModalMode::AttachFile {
                            section_id,
                            section_name,
                        },
                        input: initial,
                        hint: "Tab to autocomplete paths, Enter to attach".into(),
                    });
                }
            }
            KeyCode::Char('c') if count > 0 => {
                if let Some(OutlineRow::LocalFile {
                    section_id, entry, ..
                }) = self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    self.compile_local_entry(*section_id, entry.id);
                }
            }
            KeyCode::Char('p') if count > 0 => {
                if let Some(OutlineRow::LocalFile {
                    section_id, entry, ..
                }) = self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    self.open_or_link_companion_pdf(*section_id, entry.id, false);
                }
            }
            KeyCode::Char('P') if count > 0 => {
                if let Some(OutlineRow::LocalFile {
                    section_id, entry, ..
                }) = self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    self.open_or_link_companion_pdf(*section_id, entry.id, true);
                }
            }
            KeyCode::Char('g') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    let (section_id, section_name, links) = match row {
                        OutlineRow::Section {
                            section_id,
                            name,
                            summary,
                            ..
                        } => (*section_id, name.clone(), moodle::extract_links(summary)),
                        OutlineRow::Module {
                            section_id,
                            section_name,
                            module,
                            ..
                        } => {
                            let mut text = String::new();
                            if let Some(d) = &module.description {
                                text.push_str(d);
                                text.push('\n');
                            }
                            if let Some(p) = &module.page_content {
                                text.push_str(p);
                                text.push('\n');
                            }
                            let mut found = moodle::extract_links(&text);
                            if found.is_empty()
                                && let Some(u) = &module.url
                            {
                                found.push(TextLink {
                                    label: module.name.clone(),
                                    url: u.clone(),
                                });
                            }
                            (*section_id, section_name.clone(), found)
                        }
                        OutlineRow::LocalFile {
                            section_id, entry, ..
                        } => (*section_id, entry.name.clone(), Vec::new()),
                    };
                    self.open_links(section_id, section_name, links);
                }
            }
            KeyCode::Char('v') if count > 0 => {
                if let Some(OutlineRow::LocalFile {
                    section_id,
                    section_name,
                    entry,
                    ..
                }) = self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    self.preview_or_open_local_file(*section_id, section_name.clone(), entry);
                }
            }
            KeyCode::Char('e') if count > 0 => {
                if let Some(OutlineRow::LocalFile { entry, .. }) =
                    self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    self.pending_editor = Some(paths::expand_tilde(&entry.path));
                }
            }
            KeyCode::Char('o') if count > 0 => {
                if let Some(OutlineRow::LocalFile { entry, .. }) =
                    self.selected_row.selected().and_then(|idx| rows.get(idx))
                {
                    let expanded = paths::expand_tilde(&entry.path);
                    match downloads::open_with_xdg(&expanded.to_string_lossy()) {
                        Ok(()) => self.status = format!("Opened {}", entry.name),
                        Err(err) => self.status = format!("xdg-open failed: {err}"),
                    }
                }
            }
            KeyCode::Delete | KeyCode::Backspace if count > 0 => {
                if let Some(OutlineRow::LocalFile {
                    section_id, entry, ..
                }) = self.selected_row.selected().and_then(|idx| rows.get(idx))
                    && self.local_state.remove_local_entry(*section_id, entry.id)
                {
                    self.persist_local_state();
                    self.clamp_selections();
                    self.status = format!("Removed local link: {}", entry.name);
                }
            }
            KeyCode::Char('z') => {
                if let Some(course_id) = self.active_course_id()
                    && let Some(sections) = self.sections.get(&course_id)
                {
                    for section in sections {
                        self.collapsed_sections.insert(section.id);
                    }
                    self.clamp_selections();
                }
            }
            KeyCode::Char('Z') => {
                if let Some(course_id) = self.active_course_id()
                    && let Some(sections) = self.sections.get(&course_id)
                {
                    for section in sections {
                        self.collapsed_sections.remove(&section.id);
                    }
                    self.clamp_selections();
                }
            }
            KeyCode::Char('x') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    match row {
                        OutlineRow::Section {
                            section_id, name, ..
                        } => {
                            self.toggle_section_done(*section_id, name);
                        }
                        OutlineRow::Module {
                            section_id, module, ..
                        } => {
                            self.toggle_module_done(*section_id, module.id, &module.name);
                        }
                        OutlineRow::LocalFile {
                            section_id, entry, ..
                        } => {
                            self.toggle_module_done(*section_id, entry.id, &entry.name);
                        }
                    }
                }
            }
            KeyCode::Char('d') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    match row {
                        OutlineRow::Section {
                            section_id, name, ..
                        } => {
                            let jobs = self.section_download_jobs(*section_id, name);
                            self.download_batch(jobs, name.clone());
                        }
                        OutlineRow::Module {
                            section_id,
                            section_name,
                            module,
                            ..
                        } => {
                            if module.contents.len() == 1 {
                                self.open_or_download_file(
                                    *section_id,
                                    section_name.clone(),
                                    module.clone(),
                                    0,
                                    OpenAfter::None,
                                );
                            } else {
                                let jobs: Vec<(String, ModuleFile)> = module
                                    .contents
                                    .iter()
                                    .cloned()
                                    .map(|f| (section_name.clone(), f))
                                    .collect();
                                self.download_batch(jobs, module.name.clone());
                            }
                        }
                        OutlineRow::LocalFile { entry, .. } => {
                            self.status = format!("Already local: {}", entry.path);
                        }
                    }
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if count > 0 => {
                if let Some(row) = self.selected_row.selected().and_then(|idx| rows.get(idx)) {
                    match row {
                        OutlineRow::Section {
                            section_id,
                            name,
                            summary,
                            module_count,
                            ..
                        } => {
                            if *module_count == 0 && !summary.trim().is_empty() {
                                self.view = ContentView::TextPreview {
                                    section_id: *section_id,
                                    section_name: name.clone(),
                                    module: None,
                                    local_entry_id: None,
                                    selected_file: 0,
                                    filename: name.clone(),
                                    path: PathBuf::new(),
                                    content: summary.clone(),
                                    scroll: 0,
                                };
                            } else {
                                self.toggle_section(*section_id);
                            }
                        }
                        OutlineRow::Module {
                            section_id,
                            section_name,
                            module,
                            ..
                        } => {
                            self.open_module(*section_id, section_name.clone(), module.clone());
                        }
                        OutlineRow::LocalFile {
                            section_id,
                            section_name,
                            entry,
                            ..
                        } => {
                            self.open_local_entry(*section_id, section_name.clone(), entry);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn open_module(&mut self, section_id: u64, section_name: String, module: Module) {
        match module.kind {
            ModuleKind::Url => {
                if let Some(url) = &module.url {
                    let label = module.name.clone();
                    self.open_single_link(section_id, section_name, url.clone(), label);
                } else {
                    self.status = "Link has no URL".into();
                }
            }
            ModuleKind::Resource if module.contents.len() == 1 => {
                let mode = Self::preferred_open_mode(&module.contents[0]);
                self.open_or_download_file(section_id, section_name, module, 0, mode);
            }
            ModuleKind::Page => {
                let needs_fetch = module.page_content.is_none() && self.live.is_some();
                let course_id = self.active_course_id();
                self.view = ContentView::Detail {
                    section_id,
                    section_name,
                    module: module.clone(),
                    scroll: 0,
                    selected_file: 0,
                    loading_page: needs_fetch,
                };
                if needs_fetch && let Some(cid) = course_id {
                    self.request_page_load(cid, &module);
                }
            }
            ModuleKind::Forum => {
                let has_cached = self.forum_discussions.contains_key(&module.id);
                let loading = !has_cached && self.live.is_some();
                let mut selected = ListState::default();
                if self
                    .forum_discussions
                    .get(&module.id)
                    .is_some_and(|d| !d.is_empty())
                {
                    selected.select(Some(0));
                }
                self.view = ContentView::ForumDiscussions {
                    section_id,
                    section_name,
                    module: module.clone(),
                    selected,
                    loading,
                };
                if loading {
                    self.request_forum_discussions(&module);
                }
            }
            ModuleKind::Assign => {
                let has_cached = self.assignments.contains_key(&module.id);
                let loading = !has_cached && self.live.is_some();
                let course_id = self.active_course_id();
                self.view = ContentView::AssignmentView {
                    section_id,
                    section_name,
                    module: module.clone(),
                    scroll: 0,
                    selected_file: 0,
                    loading,
                };
                if loading && let Some(cid) = course_id {
                    self.request_assignment_details(cid, &module);
                }
            }
            _ => {
                self.view = ContentView::Detail {
                    section_id,
                    section_name,
                    module,
                    scroll: 0,
                    selected_file: 0,
                    loading_page: false,
                };
            }
        }
    }

    fn section_download_jobs(
        &self,
        section_id: u64,
        section_name: &str,
    ) -> Vec<(String, ModuleFile)> {
        let Some(course_id) = self.active_course_id() else {
            return Vec::new();
        };
        let Some(sections) = self.sections.get(&course_id) else {
            return Vec::new();
        };
        let Some(section) = sections.iter().find(|s| s.id == section_id) else {
            return Vec::new();
        };
        let mut jobs = Vec::new();
        for module in &section.modules {
            if matches!(
                module.kind,
                ModuleKind::Resource | ModuleKind::Folder | ModuleKind::Assign
            ) {
                for file in &module.contents {
                    if !file.fileurl.is_empty() {
                        jobs.push((section_name.to_owned(), file.clone()));
                    }
                }
            }
        }
        jobs
    }

    fn toggle_section(&mut self, section_id: u64) {
        if !self.collapsed_sections.remove(&section_id) {
            self.collapsed_sections.insert(section_id);
        }
        self.clamp_selections();
    }

    fn section_module_ids(&self, section_id: u64) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .active_course_id()
            .and_then(|course_id| self.sections.get(&course_id))
            .and_then(|sections| sections.iter().find(|s| s.id == section_id))
            .map(|section| section.modules.iter().map(|m| m.id).collect())
            .unwrap_or_default();
        ids.extend(
            self.local_state
                .local_entries(section_id)
                .iter()
                .map(|e| e.id),
        );
        ids
    }

    fn toggle_module_done(&mut self, section_id: u64, module_id: u64, name: &str) {
        let siblings = self.section_module_ids(section_id);
        let done = self
            .local_state
            .toggle_module(section_id, module_id, &siblings);
        self.persist_local_state();
        self.status = if done {
            format!("Marked done: {name}")
        } else {
            format!("Unmarked: {name}")
        };
    }

    fn toggle_section_done(&mut self, section_id: u64, name: &str) {
        let module_ids = self.section_module_ids(section_id);
        let done = self.local_state.toggle_section(section_id, &module_ids);
        self.persist_local_state();
        self.status = if done {
            format!("Marked week done: {name}")
        } else {
            format!("Unmarked week: {name}")
        };
    }

    fn persist_local_state(&mut self) {
        if self.is_demo {
            return;
        }
        if let Err(err) = self.local_state.save() {
            self.status = format!("Failed to save local state: {err}");
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) {
        let pos = Position::new(event.column, event.row);
        self.pointer = Some(pos);

        if self.show_help || self.deadlines_modal.is_some() {
            return;
        }
        if let Some(picker) = &mut self.theme_picker {
            if picker.list_area.contains(pos) {
                match event.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        let idx =
                            picker.selected.offset() + usize::from(pos.y - picker.list_area.y);
                        if idx < Theme::CHOICES.len() {
                            if picker.selected.selected() == Some(idx) {
                                self.handle_theme_picker_key(KeyEvent::new(
                                    KeyCode::Enter,
                                    KeyModifiers::NONE,
                                ));
                            } else {
                                picker.selected.select(Some(idx));
                                self.config.theme = Theme::CHOICES[idx];
                            }
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        self.handle_theme_picker_key(KeyEvent::new(
                            KeyCode::Up,
                            KeyModifiers::NONE,
                        ));
                    }
                    MouseEventKind::ScrollDown => {
                        self.handle_theme_picker_key(KeyEvent::new(
                            KeyCode::Down,
                            KeyModifiers::NONE,
                        ));
                    }
                    _ => {}
                }
            }
            return;
        }
        if let Some(picker) = &mut self.link_picker {
            if matches!(event.kind, MouseEventKind::ScrollUp) {
                let next = picker.selected.selected().unwrap_or(0).saturating_sub(1);
                picker.selected.select(Some(next));
            } else if matches!(event.kind, MouseEventKind::ScrollDown) && !picker.links.is_empty() {
                let next =
                    (picker.selected.selected().unwrap_or(0) + 1).min(picker.links.len() - 1);
                picker.selected.select(Some(next));
            }
            return;
        }
        if self.add_local_modal.is_some() {
            return;
        }

        if self.settings.is_some() {
            let course_id = self.active_course_id();
            let action = self.settings.as_mut().expect("settings present").mouse(
                event,
                &mut self.config,
                course_id,
            );
            match action {
                SettingsAction::Close => self.settings = None,
                SettingsAction::Updated => self.status = "Settings updated".into(),
                SettingsAction::None => {}
            }
            return;
        }

        if self.course_search_area.contains(pos) {
            if matches!(event.kind, MouseEventKind::Down(MouseButton::Left)) {
                self.focus = Focus::Courses;
                self.filter_active = true;
            }
            return;
        }

        if self.courses_area.contains(pos) {
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let index =
                        self.selected_course.offset() + usize::from(pos.y - self.courses_area.y);
                    let rows = self.sidebar_rows();
                    if let Some(row) = rows.get(index) {
                        let already_selected = self.selected_course.selected() == Some(index);
                        self.selected_course.select(Some(index));
                        match row {
                            SidebarRow::YearGroup { key, .. } => {
                                self.focus = Focus::Courses;
                                if !self.collapsed_years.remove(key) {
                                    self.collapsed_years.insert(*key);
                                }
                                self.clamp_selections();
                            }
                            SidebarRow::Course(c) => {
                                if already_selected {
                                    self.focus = Focus::Content;
                                } else {
                                    self.focus = Focus::Courses;
                                    if self.active_course_id != Some(c.id) {
                                        self.active_course_id = Some(c.id);
                                        self.on_course_changed();
                                    }
                                }
                            }
                        }
                    }
                }
                MouseEventKind::ScrollUp => {
                    self.focus = Focus::Courses;
                    self.handle_courses_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                }
                MouseEventKind::ScrollDown => {
                    self.focus = Focus::Courses;
                    self.handle_courses_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                }
                _ => {}
            }
            return;
        }

        if self.content_area.contains(pos) {
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.focus = Focus::Content;
                    if matches!(self.view, ContentView::Outline) {
                        let index =
                            self.selected_row.offset() + usize::from(pos.y - self.content_area.y);
                        let rows = self.outline_rows();
                        if index < rows.len() {
                            let already_selected = self.selected_row.selected() == Some(index);
                            self.selected_row.select(Some(index));
                            if already_selected {
                                self.handle_content_key(KeyEvent::new(
                                    KeyCode::Enter,
                                    KeyModifiers::NONE,
                                ));
                            }
                        }
                    }
                }
                MouseEventKind::ScrollUp => {
                    self.focus = Focus::Content;
                    self.handle_content_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                }
                MouseEventKind::ScrollDown => {
                    self.focus = Focus::Content;
                    self.handle_content_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                }
                _ => {}
            }
        }
    }

    fn render(&mut self, frame: &mut Frame) {
        let course_id = self.active_course_id();
        let chrome = self.config.chrome(course_id);
        let full = frame.area();
        frame.render_widget(Block::new().style(chrome.canvas_style()), full);

        let [main_area, footer_area] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(full);

        let sidebar_width = if main_area.width < 52 {
            (main_area.width / 2).max(16).min(main_area.width)
        } else {
            (main_area.width / 3).clamp(24, 38).min(main_area.width)
        };
        let [sidebar_area, content_outer] =
            Layout::horizontal([Constraint::Length(sidebar_width), Constraint::Min(0)])
                .areas(main_area);

        self.render_courses_sidebar(frame, sidebar_area, chrome);
        self.render_content_pane(frame, content_outer, chrome);
        self.render_footer(frame, footer_area, chrome);

        if let Some(settings) = &mut self.settings {
            settings.render(frame, full, &self.config, course_id);
        }
        if let Some(modal) = &self.add_local_modal {
            render_add_local_modal(frame, full, modal, chrome);
        }
        if let Some(picker) = &mut self.link_picker {
            render_link_picker_modal(frame, full, picker, chrome);
        }
        if let Some(picker) = &mut self.theme_picker {
            render_theme_picker_modal(frame, full, picker, chrome);
        }
        if let Some(modal) = &mut self.deadlines_modal {
            render_deadlines_modal(frame, full, modal, &self.local_state, chrome);
        }
        if self.show_help {
            render_help_modal(frame, full, chrome);
        }
    }

    fn render_courses_sidebar(&mut self, frame: &mut Frame, area: Rect, chrome: Chrome) {
        let border_color = if self.focus == Focus::Courses {
            chrome.accent
        } else {
            chrome.border
        };
        let visible_count = self.visible_courses().len();
        let title = if self.courses.is_empty() {
            " Courses ".to_owned()
        } else {
            format!(" Courses ({visible_count}) ")
        };
        let block = Block::bordered()
            .title(title)
            .style(chrome.panel())
            .border_style(Style::new().fg(border_color));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [search_rect, list_area] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);
        self.course_search_area = search_rect;
        self.courses_area = list_area;

        let is_searching = self.filter_active && self.focus == Focus::Courses;
        let has_course_query = !self.filter_query.is_empty() && self.focus == Focus::Courses;
        let search_line = if is_searching {
            Line::from(vec![
                Span::styled(
                    "/ ",
                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}_", self.filter_query),
                    Style::new().fg(chrome.text),
                ),
            ])
        } else if has_course_query {
            right_aligned_line(
                vec![
                    Span::styled("/ ", Style::new().fg(chrome.accent)),
                    Span::styled(self.filter_query.clone(), Style::new().fg(chrome.text)),
                ],
                Span::styled("Esc", Style::new().fg(chrome.muted)),
                usize::from(search_rect.width).saturating_sub(1),
            )
        } else {
            Line::from(vec![
                Span::styled("/ ", Style::new().fg(chrome.accent)),
                Span::styled("Search courses…", Style::new().fg(chrome.muted)),
            ])
        };
        let search_block = Block::new()
            .borders(Borders::BOTTOM)
            .border_style(Style::new().fg(if is_searching {
                chrome.accent
            } else {
                chrome.border
            }))
            .style(if is_searching {
                chrome.selection()
            } else {
                chrome.panel()
            });
        frame.render_widget(Paragraph::new(search_line).block(search_block), search_rect);

        let hovered = self.pointer.and_then(|pos| {
            list_area
                .contains(pos)
                .then(|| self.selected_course.offset() + usize::from(pos.y - list_area.y))
        });

        let rows = self.sidebar_rows();
        if rows.is_empty() {
            let empty_msg = if self.courses.is_empty() {
                "No courses loaded."
            } else {
                "No matching courses."
            };
            frame.render_widget(
                Paragraph::new(empty_msg).style(Style::new().fg(chrome.muted).bg(chrome.panel)),
                list_area,
            );
            return;
        }

        let row_width = usize::from(list_area.width).saturating_sub(1);
        let items: Vec<ListItem<'static>> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let mut style = chrome.panel();
                if hovered == Some(index) && self.selected_course.selected() != Some(index) {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                match row {
                    SidebarRow::YearGroup {
                        label,
                        count,
                        is_current,
                        collapsed,
                        ..
                    } => {
                        let arrow = if *collapsed { "▸ " } else { "▾ " };
                        let label_style = if *is_current {
                            Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(chrome.muted).add_modifier(Modifier::BOLD)
                        };
                        let count_style = if *is_current {
                            Style::new().fg(chrome.accent)
                        } else {
                            Style::new().fg(chrome.muted)
                        };
                        let line = right_aligned_line(
                            vec![
                                Span::styled(arrow, label_style),
                                Span::styled(label.clone(), label_style),
                            ],
                            Span::styled(format!("({count})"), count_style),
                            row_width,
                        );
                        ListItem::new(line).style(style)
                    }
                    SidebarRow::Course(course) => {
                        let star = if course.is_favourite { "★ " } else { "  " };
                        let line = Line::from(vec![
                            Span::raw("  "),
                            Span::styled(star, Style::new().fg(chrome.accent)),
                            Span::styled(course.fullname.clone(), Style::new().fg(chrome.text)),
                        ]);
                        ListItem::new(line).style(style)
                    }
                }
            })
            .collect();

        let highlight = if is_searching {
            chrome.panel()
        } else if self.focus == Focus::Courses {
            chrome.selection().add_modifier(Modifier::BOLD)
        } else {
            chrome.selection()
        };
        let list = List::new(items)
            .style(chrome.panel())
            .highlight_style(highlight);
        frame.render_stateful_widget(list, list_area, &mut self.selected_course);
    }

    fn render_content_pane(&mut self, frame: &mut Frame, area: Rect, chrome: Chrome) {
        let border_color = if self.focus == Focus::Content {
            chrome.accent
        } else {
            chrome.border
        };

        let header_title = match self.active_course() {
            Some(course) => {
                let section_ids: Vec<u64> = self
                    .sections
                    .get(&course.id)
                    .map(|secs| secs.iter().map(|s| s.id).collect())
                    .unwrap_or_default();
                if let Some(total) = self.local_state.total_score(&section_ids) {
                    let pct = ((total.earned / total.max) * 100.0).round() as i64;
                    format!(
                        " {} — {}  [{} pts · {}%] ",
                        course.shortname,
                        course.fullname,
                        total.format_short(),
                        pct
                    )
                } else {
                    format!(" {} — {} ", course.shortname, course.fullname)
                }
            }
            None => format!(" {} ", self.site_label),
        };

        let block = Block::bordered()
            .title(header_title)
            .style(chrome.canvas_style())
            .border_style(Style::new().fg(border_color));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let active_course = self.active_course().cloned();
        let dl_base = active_course
            .as_ref()
            .and_then(|course| self.config.resolved_course_download_dir(course).ok());
        match &mut self.view {
            ContentView::ImagePreview { title, image, .. } => {
                self.content_area = inner;
                let [header_area, img_area] =
                    Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);
                let (w, h) = image.dimensions;
                let header = right_aligned_line(
                    vec![
                        Span::styled(
                            "[IMG] ",
                            Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            title.clone(),
                            Style::new().fg(chrome.text).add_modifier(Modifier::BOLD),
                        ),
                    ],
                    Span::styled(format!("{w}×{h}"), Style::new().fg(chrome.muted)),
                    usize::from(header_area.width).saturating_sub(1),
                );
                frame.render_widget(
                    Paragraph::new(header)
                        .block(
                            Block::new()
                                .borders(Borders::BOTTOM)
                                .border_style(Style::new().fg(chrome.border))
                                .style(chrome.canvas_style()),
                        )
                        .style(chrome.canvas_style()),
                    header_area,
                );
                frame.render_stateful_widget(
                    StatefulImage::default(),
                    img_area,
                    &mut image.protocol,
                );
                return;
            }
            ContentView::TextPreview {
                filename,
                content,
                scroll,
                ..
            } => {
                self.content_area = inner;
                let [header_area, body_area] =
                    Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);
                let header = right_aligned_line(
                    vec![
                        Span::styled(
                            "[TEXT] ",
                            Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            filename.clone(),
                            Style::new().fg(chrome.text).add_modifier(Modifier::BOLD),
                        ),
                    ],
                    Span::styled(
                        "e Edit  o External  Esc Back",
                        Style::new().fg(chrome.muted),
                    ),
                    usize::from(header_area.width).saturating_sub(1),
                );
                frame.render_widget(
                    Paragraph::new(header)
                        .block(
                            Block::new()
                                .borders(Borders::BOTTOM)
                                .border_style(Style::new().fg(chrome.border))
                                .style(chrome.canvas_style()),
                        )
                        .style(chrome.canvas_style()),
                    header_area,
                );
                let styled_lines: Vec<Line> = content
                    .lines()
                    .map(|l| styled_text_line(l, Style::new().fg(chrome.text), chrome))
                    .collect();
                frame.render_widget(
                    Paragraph::new(styled_lines)
                        .style(chrome.canvas_style())
                        .wrap(Wrap { trim: false })
                        .scroll((*scroll, 0)),
                    body_area,
                );
                return;
            }
            ContentView::Detail {
                section_name,
                module,
                scroll,
                selected_file,
                loading_page,
                ..
            } => {
                self.content_area = inner;
                let done = self.local_state.is_module_done(module.id);
                render_module_detail(
                    frame,
                    inner,
                    module,
                    done,
                    *loading_page,
                    *scroll,
                    *selected_file,
                    section_name,
                    dl_base.as_deref(),
                    chrome,
                );
                return;
            }
            ContentView::ForumDiscussions {
                module,
                selected,
                loading,
                ..
            } => {
                self.content_area = inner;
                let discussions = self
                    .forum_discussions
                    .get(&module.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                render_forum_discussions(
                    frame,
                    inner,
                    module,
                    discussions,
                    selected,
                    *loading,
                    chrome,
                );
                return;
            }
            ContentView::ForumThread {
                module,
                discussion,
                scroll,
                selected_attachment,
                loading,
                ..
            } => {
                self.content_area = inner;
                let posts = self
                    .discussion_posts
                    .get(&discussion.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                render_forum_thread(
                    frame,
                    inner,
                    module,
                    discussion,
                    posts,
                    *scroll,
                    *selected_attachment,
                    *loading,
                    chrome,
                );
                return;
            }
            ContentView::AssignmentView {
                section_name,
                module,
                scroll,
                selected_file,
                loading,
                ..
            } => {
                self.content_area = inner;
                let done = self.local_state.is_module_done(module.id);
                let details = self.assignments.get(&module.id);
                render_assignment_view(
                    frame,
                    inner,
                    module,
                    details,
                    done,
                    *loading,
                    *scroll,
                    *selected_file,
                    section_name,
                    dl_base.as_deref(),
                    chrome,
                );
                return;
            }
            ContentView::Outline => {}
        }

        let list_area = if (self.filter_active || !self.filter_query.is_empty())
            && self.focus == Focus::Content
        {
            let [filter_rect, rest] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
            let cursor = if self.filter_active { "_" } else { "" };
            let line = Line::from(vec![
                Span::styled("/ ", Style::new().fg(chrome.accent)),
                Span::styled(
                    format!("{}{}", self.filter_query, cursor),
                    Style::new().fg(chrome.text),
                ),
            ]);
            frame.render_widget(
                Paragraph::new(line).style(chrome.canvas_style()),
                filter_rect,
            );
            rest
        } else {
            inner
        };

        self.content_area = list_area;

        let rows = self.outline_rows();
        if rows.is_empty() {
            let msg = if self.is_loading_active_course() {
                "Loading from Moodle..."
            } else if self.courses.is_empty() {
                "No enrolled courses found."
            } else {
                "No sections or matching items in this course."
            };
            frame.render_widget(
                Paragraph::new(msg).style(Style::new().fg(chrome.muted).bg(chrome.canvas)),
                list_area,
            );
            return;
        }

        let hovered = self.pointer.and_then(|pos| {
            list_area
                .contains(pos)
                .then(|| self.selected_row.offset() + usize::from(pos.y - list_area.y))
        });

        let row_width = usize::from(list_area.width).saturating_sub(1);
        let items: Vec<ListItem<'static>> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let mut style = chrome.canvas_style();
                if hovered == Some(index) && self.selected_row.selected() != Some(index) {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                match row {
                    OutlineRow::Section {
                        name,
                        summary,
                        module_count,
                        done_count,
                        done,
                        score,
                        is_current_week,
                        collapsed,
                        ..
                    } => {
                        let is_empty = *module_count == 0;
                        let is_description_only = is_empty && !summary.trim().is_empty();
                        let prefix = if is_empty {
                            if *done { "✓ " } else { "  " }
                        } else if *done {
                            if *collapsed { "▸ ✓ " } else { "▾ ✓ " }
                        } else if *collapsed {
                            "▸ "
                        } else {
                            "▾ "
                        };
                        let title_style = if *done {
                            Style::new()
                                .fg(chrome.muted)
                                .add_modifier(Modifier::BOLD | Modifier::CROSSED_OUT)
                        } else if *is_current_week {
                            Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(chrome.text).add_modifier(Modifier::BOLD)
                        };
                        let mut parts: Vec<String> = Vec::new();
                        if *is_current_week {
                            parts.push("this week".to_owned());
                        }
                        if let Some(s) = score {
                            parts.push(format!("{} pts", s.format_short()));
                        }
                        if is_description_only {
                            parts.push(if *done { "info ✓" } else { "info" }.to_owned());
                        } else if *done && *module_count > 0 {
                            parts.push(format!("{done_count}/{module_count} ✓"));
                        } else if *done {
                            parts.push("✓".to_owned());
                        } else if *done_count > 0 {
                            parts.push(format!("{done_count}/{module_count}"));
                        }
                        let right_label = parts.join(" · ");
                        let right_style = if *done || *is_current_week || score.is_some() {
                            Style::new().fg(chrome.accent)
                        } else {
                            Style::new().fg(chrome.muted)
                        };
                        let line = right_aligned_line(
                            vec![
                                Span::styled(
                                    prefix,
                                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(name.clone(), title_style),
                            ],
                            Span::styled(right_label, right_style),
                            row_width,
                        );
                        ListItem::new(line).style(style)
                    }
                    OutlineRow::Module { module, done, .. } => {
                        let meta = module_summary_suffix(module);
                        let check = if *done { "✓ " } else { "  " };
                        let title_style = if *done {
                            Style::new()
                                .fg(chrome.muted)
                                .add_modifier(Modifier::CROSSED_OUT)
                        } else {
                            Style::new().fg(chrome.text)
                        };
                        let badge_style = if *done {
                            Style::new().fg(chrome.muted)
                        } else {
                            Style::new().fg(chrome.accent)
                        };
                        let badge_text = format!("{:<7}", format!("[{}]", module.badge()));
                        let line = right_aligned_line(
                            vec![
                                Span::raw("  "),
                                Span::styled(check, Style::new().fg(chrome.accent)),
                                Span::styled(badge_text, badge_style),
                                Span::styled(module.name.clone(), title_style),
                            ],
                            Span::styled(meta, Style::new().fg(chrome.muted)),
                            row_width,
                        );
                        ListItem::new(line).style(style)
                    }
                    OutlineRow::LocalFile { entry, done, .. } => {
                        let check = if *done { "✓ " } else { "  " };
                        let title_style = if *done {
                            Style::new()
                                .fg(chrome.muted)
                                .add_modifier(Modifier::CROSSED_OUT)
                        } else {
                            Style::new().fg(chrome.text)
                        };
                        let badge_style = if *done {
                            Style::new().fg(chrome.muted)
                        } else {
                            Style::new().fg(chrome.accent)
                        };
                        let expanded = paths::expand_tilde(&entry.path);
                        let pdf_tag = match &entry.pdf_path {
                            Some(pdf) if paths::expand_tilde(pdf).is_file() => "PDF · ",
                            Some(_) => "PDF missing · ",
                            None => "",
                        };
                        let meta = match fs::metadata(&expanded) {
                            Ok(m) => format!("local · {pdf_tag}({})", format_bytes(m.len())),
                            Err(_) => format!("local · {pdf_tag}(missing)"),
                        };
                        let meta_style = if !pdf_tag.is_empty() && !pdf_tag.contains("missing") {
                            Style::new().fg(chrome.accent)
                        } else {
                            Style::new().fg(chrome.muted)
                        };
                        let line = right_aligned_line(
                            vec![
                                Span::raw("  "),
                                Span::styled(check, Style::new().fg(chrome.accent)),
                                Span::styled("[LOC]  ", badge_style),
                                Span::styled(entry.name.clone(), title_style),
                            ],
                            Span::styled(meta, meta_style),
                            row_width,
                        );
                        ListItem::new(line).style(style)
                    }
                }
            })
            .collect();

        let highlight = if self.focus == Focus::Content {
            chrome.selection().add_modifier(Modifier::BOLD)
        } else {
            chrome.canvas_style()
        };
        let list = List::new(items)
            .style(chrome.canvas_style())
            .highlight_style(highlight);
        frame.render_stateful_widget(list, list_area, &mut self.selected_row);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect, chrome: Chrome) {
        let hints = if self.show_help {
            "? / Esc Close help"
        } else if self.deadlines_modal.is_some() {
            "↑↓ Select   Enter Open assignment   Esc Close"
        } else if self.theme_picker.is_some() {
            "↑↓ Preview theme   Enter Confirm   Esc Keep current"
        } else if self.settings.as_ref().is_some_and(Settings::is_editing) {
            "Enter Save   Esc Cancel"
        } else if self.settings.is_some() {
            "↑↓ Select   ←→ Change   Enter Edit   Esc Close"
        } else if self.filter_active {
            "Type to filter   Enter Apply   Esc Clear"
        } else if self.link_picker.is_some() {
            "Space Mark  a All  Enter Open  d Download  D All  Esc Close"
        } else if self.add_local_modal.is_some() {
            "Tab Complete   Enter Confirm   Ctrl+U Clear   Esc Cancel"
        } else if matches!(self.view, ContentView::ImagePreview { .. }) {
            "o External   Esc/← Back   ? Help   q Quit"
        } else if matches!(self.view, ContentView::TextPreview { .. }) {
            "↑↓ Scroll   g Links   e Edit   c Compile   p/P PDF   Esc/← Back   ? Help"
        } else if matches!(self.view, ContentView::ForumDiscussions { .. }) {
            "↑↓ Select   Enter Open   o Browser   r Refresh   Esc/← Back   ? Help"
        } else if matches!(self.view, ContentView::ForumThread { .. }) {
            "↑↓ Scroll   g Links   [/] Attachment   Enter/d File   Esc/← Back   ? Help"
        } else if matches!(
            self.view,
            ContentView::AssignmentView { .. } | ContentView::Detail { .. }
        ) {
            "↑↓ Move   Enter Open   g Links   d/D Download   x Done   Esc/← Back   ? Help"
        } else if self.focus == Focus::Content {
            "Enter Open   a Local   c Compile   m Marks   u Deadlines   x Done   ? Help   q Quit"
        } else {
            "↑↓ Move   → Course   / Search   u Deadlines   r Refresh   t Settings   ? Help   q Quit"
        };

        let left_status = if self.status.is_empty() {
            String::new()
        } else {
            format!(" {}", self.status)
        };

        let line = right_aligned_line(
            vec![Span::styled(left_status, Style::new().fg(chrome.accent))],
            Span::styled(format!("{hints} "), Style::new().fg(chrome.muted)),
            usize::from(area.width),
        );

        frame.render_widget(Paragraph::new(line).style(chrome.panel()), area);
    }
}

fn render_forum_discussions(
    frame: &mut Frame,
    area: Rect,
    module: &Module,
    discussions: &[ForumDiscussion],
    selected: &mut ListState,
    loading: bool,
    chrome: Chrome,
) {
    let [header_area, body_area] =
        Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(area);

    let header_block = Block::new()
        .borders(Borders::BOTTOM)
        .border_style(Style::new().fg(chrome.border))
        .style(chrome.canvas_style());
    let header_lines = vec![
        Line::from(vec![
            Span::styled(
                "[NEWS] ",
                Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                module.name.as_str(),
                Style::new().fg(chrome.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            module
                .description
                .as_deref()
                .unwrap_or("Forum & announcements"),
            Style::new().fg(chrome.muted),
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines)
            .block(header_block)
            .style(chrome.canvas_style()),
        header_area,
    );

    if loading {
        frame.render_widget(
            Paragraph::new("Loading discussions from Moodle...")
                .style(Style::new().fg(chrome.muted).bg(chrome.canvas)),
            body_area,
        );
        return;
    }

    if discussions.is_empty() {
        frame.render_widget(
            Paragraph::new("No discussions posted yet.")
                .style(Style::new().fg(chrome.muted).bg(chrome.canvas)),
            body_area,
        );
        return;
    }

    let row_width = usize::from(body_area.width).saturating_sub(1);
    let items: Vec<ListItem<'static>> = discussions
        .iter()
        .map(|d| {
            let pin = if d.pinned { "PIN " } else { "    " };
            let replies = if d.num_replies == 0 {
                String::new()
            } else if d.num_replies == 1 {
                " · 1 reply".to_owned()
            } else {
                format!(" · {} replies", d.num_replies)
            };
            let right_text = format!(
                "{} · {}{}",
                d.author,
                dates::format_unix_date(d.modified),
                replies
            );
            let line = right_aligned_line(
                vec![
                    Span::styled(
                        pin,
                        Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(d.subject.clone(), Style::new().fg(chrome.text)),
                ],
                Span::styled(right_text, Style::new().fg(chrome.muted)),
                row_width,
            );
            ListItem::new(line).style(chrome.canvas_style())
        })
        .collect();

    let list = List::new(items)
        .style(chrome.canvas_style())
        .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));
    frame.render_stateful_widget(list, body_area, selected);
}

#[allow(clippy::too_many_arguments)]
fn render_forum_thread(
    frame: &mut Frame,
    area: Rect,
    module: &Module,
    discussion: &ForumDiscussion,
    posts: &[ForumPost],
    scroll: u16,
    selected_attachment: usize,
    loading: bool,
    chrome: Chrome,
) {
    let [header_area, body_area] =
        Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(area);

    let header_block = Block::new()
        .borders(Borders::BOTTOM)
        .border_style(Style::new().fg(chrome.border))
        .style(chrome.canvas_style());
    let header_lines = vec![
        Line::from(vec![
            Span::styled(
                format!("[{}] ", module.name),
                Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                discussion.subject.as_str(),
                Style::new().fg(chrome.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            format!(
                "Started by {} · {}",
                discussion.author,
                dates::format_unix_datetime(discussion.modified)
            ),
            Style::new().fg(chrome.muted),
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines)
            .block(header_block)
            .style(chrome.canvas_style()),
        header_area,
    );

    if loading {
        frame.render_widget(
            Paragraph::new("Loading thread posts from Moodle...")
                .style(Style::new().fg(chrome.muted).bg(chrome.canvas)),
            body_area,
        );
        return;
    }

    let row_width = usize::from(body_area.width).saturating_sub(1);
    let mut lines: Vec<Line> = Vec::new();
    let mut attachment_idx = 0usize;

    if posts.is_empty() {
        for line in discussion.message.lines() {
            lines.push(styled_text_line(line, Style::new().fg(chrome.text), chrome));
        }
    } else {
        for (idx, post) in posts.iter().enumerate() {
            if idx > 0 {
                lines.push(Line::from(Span::styled(
                    "─".repeat(row_width.min(80)),
                    Style::new().fg(chrome.border),
                )));
            }
            lines.push(right_aligned_line(
                vec![Span::styled(
                    post.author.clone(),
                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                )],
                Span::styled(
                    dates::format_unix_datetime(post.created),
                    Style::new().fg(chrome.muted),
                ),
                row_width,
            ));
            lines.push(Line::raw(""));
            for line in post.message.lines() {
                lines.push(styled_text_line(line, Style::new().fg(chrome.text), chrome));
            }
            if !post.attachments.is_empty() {
                lines.push(Line::raw(""));
                for file in &post.attachments {
                    let is_sel = attachment_idx == selected_attachment;
                    let prefix = if is_sel { "▸ " } else { "  " };
                    let style = if is_sel {
                        chrome.selection().add_modifier(Modifier::BOLD)
                    } else {
                        chrome.canvas_style()
                    };
                    lines.push(
                        right_aligned_line(
                            vec![
                                Span::styled(prefix, Style::new().fg(chrome.accent)),
                                Span::styled("[FILE] ", Style::new().fg(chrome.accent)),
                                Span::styled(file.filename.clone(), Style::new().fg(chrome.text)),
                            ],
                            Span::styled(
                                format!("({})", format_bytes(file.filesize)),
                                Style::new().fg(chrome.muted),
                            ),
                            row_width,
                        )
                        .style(style),
                    );
                    attachment_idx += 1;
                }
            }
            lines.push(Line::raw(""));
        }
    }

    frame.render_widget(
        Paragraph::new(lines)
            .style(chrome.canvas_style())
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        body_area,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_assignment_view(
    frame: &mut Frame,
    area: Rect,
    module: &Module,
    details: Option<&AssignmentDetails>,
    done: bool,
    loading: bool,
    scroll: u16,
    selected_file: usize,
    section_name: &str,
    download_base: Option<&Path>,
    chrome: Chrome,
) {
    let [header_area, body_area] =
        Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(area);

    let header_block = Block::new()
        .borders(Borders::BOTTOM)
        .border_style(Style::new().fg(chrome.border))
        .style(chrome.canvas_style());
    let done_prefix = if done { "✓ " } else { "" };
    let header_lines = vec![
        right_aligned_line(
            vec![
                Span::styled(
                    format!("{done_prefix}[TASK] "),
                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    module.name.clone(),
                    Style::new().fg(chrome.text).add_modifier(Modifier::BOLD),
                ),
            ],
            Span::styled(
                if done { "Done" } else { "" },
                Style::new().fg(chrome.accent),
            ),
            usize::from(header_area.width).saturating_sub(1),
        ),
        Line::from(Span::styled(
            module
                .url
                .as_deref()
                .unwrap_or("Press Esc or ← to return to course outline"),
            Style::new().fg(chrome.muted),
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines)
            .block(header_block)
            .style(chrome.canvas_style()),
        header_area,
    );

    let row_width = usize::from(body_area.width).saturating_sub(1);
    let mut lines: Vec<Line> = Vec::new();

    if loading {
        lines.push(Line::from(Span::styled(
            "Loading assignment details from Moodle...",
            Style::new().fg(chrome.muted),
        )));
    } else if let Some(d) = details {
        if let Some(due) = d.due_date {
            lines.push(Line::from(vec![
                Span::styled("Due:         ", Style::new().fg(chrome.muted)),
                Span::styled(
                    format!(
                        "{}  ({})",
                        dates::format_unix_datetime(due),
                        dates::format_relative_due(due)
                    ),
                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        if let Some(cutoff) = d.cutoff_date {
            lines.push(Line::from(vec![
                Span::styled("Cut-off:     ", Style::new().fg(chrome.muted)),
                Span::styled(
                    dates::format_unix_datetime(cutoff),
                    Style::new().fg(chrome.text),
                ),
            ]));
        }
        if let Some(sub) = &d.submission_status {
            let label = match sub.as_str() {
                "submitted" => "Submitted",
                "draft" => "Draft (not submitted)",
                "new" => "Not submitted",
                other => other,
            };
            lines.push(Line::from(vec![
                Span::styled("Submission:  ", Style::new().fg(chrome.muted)),
                Span::styled(label, Style::new().fg(chrome.text)),
            ]));
        }
        if let Some(grad) = &d.grading_status {
            let mut text = match grad.as_str() {
                "graded" => "Graded".to_owned(),
                "notgraded" => "Not graded".to_owned(),
                other => other.to_owned(),
            };
            if let Some(grade) = &d.grade {
                text.push_str(&format!(" — {grade}"));
            }
            lines.push(Line::from(vec![
                Span::styled("Grading:     ", Style::new().fg(chrome.muted)),
                Span::styled(text, Style::new().fg(chrome.text)),
            ]));
        }
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }

        if !d.intro.trim().is_empty() {
            for line in d.intro.lines() {
                lines.push(styled_text_line(line, Style::new().fg(chrome.text), chrome));
            }
            lines.push(Line::raw(""));
        }

        let mut file_idx = 0usize;
        if !d.intro_attachments.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("Attachments ({}):", d.intro_attachments.len()),
                Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
            )));
            for file in &d.intro_attachments {
                lines.push(render_file_row(
                    file,
                    file_idx == selected_file,
                    section_name,
                    download_base,
                    row_width,
                    chrome,
                ));
                file_idx += 1;
            }
            lines.push(Line::raw(""));
        }

        if !d.submission_files.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("Your submission ({}):", d.submission_files.len()),
                Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
            )));
            for file in &d.submission_files {
                lines.push(render_file_row(
                    file,
                    file_idx == selected_file,
                    section_name,
                    download_base,
                    row_width,
                    chrome,
                ));
                file_idx += 1;
            }
        }
    } else if let Some(desc) = &module.description {
        for line in desc.lines() {
            lines.push(Line::from(Span::styled(
                line.to_owned(),
                Style::new().fg(chrome.text),
            )));
        }
    }

    frame.render_widget(
        Paragraph::new(lines)
            .style(chrome.canvas_style())
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        body_area,
    );
}

fn render_file_row(
    file: &ModuleFile,
    is_selected: bool,
    section_name: &str,
    download_base: Option<&Path>,
    row_width: usize,
    chrome: Chrome,
) -> Line<'static> {
    let prefix = if is_selected { "▸ " } else { "  " };
    let row_style = if is_selected {
        chrome.selection().add_modifier(Modifier::BOLD)
    } else {
        chrome.canvas_style()
    };
    let path_prefix = if file.filepath.is_empty() || file.filepath == "/" {
        String::new()
    } else {
        file.filepath.clone()
    };
    let is_local = download_base.is_some_and(|base| {
        let p = downloads::target_path_in_dir(base, section_name, file);
        downloads::is_downloaded(&p, file.filesize)
    });
    let right_meta = if is_local {
        format!("local · ({})", format_bytes(file.filesize))
    } else {
        format!("({})", format_bytes(file.filesize))
    };
    let right_style = if is_local {
        Style::new().fg(chrome.accent)
    } else {
        Style::new().fg(chrome.muted)
    };
    right_aligned_line(
        vec![
            Span::styled(prefix, Style::new().fg(chrome.accent)),
            Span::styled(
                format!("{path_prefix}{}", file.filename),
                Style::new().fg(chrome.text),
            ),
        ],
        Span::styled(right_meta, right_style),
        row_width,
    )
    .style(row_style)
}

#[allow(clippy::too_many_arguments)]
fn render_module_detail(
    frame: &mut Frame,
    area: Rect,
    module: &Module,
    done: bool,
    loading_page: bool,
    scroll: u16,
    selected_file: usize,
    section_name: &str,
    download_base: Option<&Path>,
    chrome: Chrome,
) {
    let [header_area, body_area] =
        Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(area);

    let header_block = Block::new()
        .borders(Borders::BOTTOM)
        .border_style(Style::new().fg(chrome.border))
        .style(chrome.canvas_style());
    let done_prefix = if done { "✓ " } else { "" };
    let header_lines = vec![
        right_aligned_line(
            vec![
                Span::styled(
                    format!("{done_prefix}[{}] ", module.badge()),
                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    module.name.clone(),
                    Style::new().fg(chrome.text).add_modifier(Modifier::BOLD),
                ),
            ],
            Span::styled(
                if done { "Done" } else { "" },
                Style::new().fg(chrome.accent),
            ),
            usize::from(header_area.width).saturating_sub(1),
        ),
        Line::from(Span::styled(
            module
                .url
                .as_deref()
                .unwrap_or("Press Esc or ← to return to course outline"),
            Style::new().fg(chrome.muted),
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines)
            .block(header_block)
            .style(chrome.canvas_style()),
        header_area,
    );

    let mut lines: Vec<Line> = Vec::new();
    if let Some(desc) = &module.description
        && !desc.trim().is_empty()
    {
        for line in desc.lines() {
            lines.push(styled_text_line(line, Style::new().fg(chrome.text), chrome));
        }
        lines.push(Line::raw(""));
    }

    if loading_page {
        lines.push(Line::from(Span::styled(
            "Loading page content from Moodle...",
            Style::new().fg(chrome.muted),
        )));
        lines.push(Line::raw(""));
    } else if let Some(content) = &module.page_content {
        for line in content.lines() {
            lines.push(styled_text_line(line, Style::new().fg(chrome.text), chrome));
        }
        lines.push(Line::raw(""));
    }

    if !module.contents.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("Files ({}):", module.contents.len()),
            Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
        )));
        for (idx, file) in module.contents.iter().enumerate() {
            let is_selected = idx == selected_file;
            let prefix = if is_selected { "▸ " } else { "  " };
            let row_style = if is_selected {
                chrome.selection().add_modifier(Modifier::BOLD)
            } else {
                chrome.canvas_style()
            };
            let path_prefix = if file.filepath.is_empty() || file.filepath == "/" {
                String::new()
            } else {
                file.filepath.clone()
            };
            let is_local = download_base.is_some_and(|base| {
                let p = downloads::target_path_in_dir(base, section_name, file);
                downloads::is_downloaded(&p, file.filesize)
            });
            let right_meta = if is_local {
                format!("local  ({})", format_bytes(file.filesize))
            } else {
                format!("({})", format_bytes(file.filesize))
            };
            let right_style = if is_local {
                Style::new().fg(chrome.accent)
            } else {
                Style::new().fg(chrome.muted)
            };
            let line = right_aligned_line(
                vec![
                    Span::styled(prefix, Style::new().fg(chrome.accent)),
                    Span::styled(
                        format!("{path_prefix}{}", file.filename),
                        Style::new().fg(chrome.text),
                    ),
                ],
                Span::styled(right_meta, right_style),
                usize::from(body_area.width).saturating_sub(1),
            )
            .style(row_style);
            lines.push(line);
        }
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No additional details available.",
            Style::new().fg(chrome.muted),
        )));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .style(chrome.canvas_style())
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        body_area,
    );
}

fn module_summary_suffix(module: &Module) -> String {
    match module.kind {
        ModuleKind::Folder => format!("({} files)", module.contents.len()),
        ModuleKind::Resource => module
            .contents
            .first()
            .map(|f| format!("({})", format_bytes(f.filesize)))
            .unwrap_or_default(),
        ModuleKind::Url => module.url.clone().unwrap_or_default(),
        _ => String::new(),
    }
}

fn right_aligned_line(
    mut left: Vec<Span<'static>>,
    right: Span<'static>,
    width: usize,
) -> Line<'static> {
    let right_w = right.width();
    if right_w == 0 || width == 0 {
        return Line::from(left);
    }

    let left_w: usize = left.iter().map(Span::width).sum();
    if left_w + 2 + right_w <= width {
        let gap = width - left_w - right_w;
        left.push(Span::raw(" ".repeat(gap)));
        left.push(right);
        return Line::from(left);
    }

    // Truncate the last span in `left` to keep `right` cleanly aligned on the right edge.
    let min_gap = 2;
    if width <= right_w + min_gap {
        return Line::from(left);
    }
    let budget = width - right_w - min_gap;
    let prefix_w: usize = left
        .iter()
        .take(left.len().saturating_sub(1))
        .map(Span::width)
        .sum();

    if let Some(last) = left.last_mut() {
        let last_budget = budget.saturating_sub(prefix_w);
        if last_budget == 0 {
            last.content = String::new().into();
        } else {
            let truncated = truncate_with_ellipsis(last.content.as_ref(), last_budget);
            last.content = truncated.into();
        }
    }

    let new_left_w: usize = left.iter().map(Span::width).sum();
    let gap = width.saturating_sub(new_left_w + right_w).max(1);
    left.push(Span::raw(" ".repeat(gap)));
    left.push(right);
    Line::from(left)
}

fn truncate_with_ellipsis(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if Span::raw(text).width() <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    let target = max_width - 1;
    for ch in text.chars() {
        let w = Span::raw(ch.to_string()).width();
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture
        );
        let _ = self.terminal.show_cursor();
    }
}

fn styled_text_line(text: &str, base_style: Style, chrome: Chrome) -> Line<'static> {
    let link_style = Style::new()
        .fg(chrome.accent)
        .add_modifier(Modifier::UNDERLINED);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        // Render `[label](https://...)` as only the underlined, highlighted `label`!
        if let Some(open_bracket) = rest.find('[')
            && let Some(close_bracket_rel) = rest[open_bracket + 1..].find("](")
        {
            let close_bracket = open_bracket + 1 + close_bracket_rel;
            let after_paren = &rest[close_bracket + 2..];
            if (after_paren.starts_with("https://") || after_paren.starts_with("http://"))
                && let Some(close_paren) = after_paren.find(')')
            {
                push_bare_url_spans(&rest[..open_bracket], base_style, link_style, &mut spans);
                let label = rest[open_bracket + 1..close_bracket].trim();
                let display = if label.is_empty() {
                    after_paren[..close_paren].trim()
                } else {
                    label
                };
                spans.push(Span::styled(display.to_owned(), link_style));
                rest = &after_paren[close_paren + 1..];
                continue;
            }
            push_bare_url_spans(&rest[..=open_bracket], base_style, link_style, &mut spans);
            rest = &rest[open_bracket + 1..];
            continue;
        }
        push_bare_url_spans(rest, base_style, link_style, &mut spans);
        break;
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base_style));
    }
    Line::from(spans)
}

fn push_bare_url_spans(
    mut text: &str,
    base_style: Style,
    url_style: Style,
    spans: &mut Vec<Span<'static>>,
) {
    while let Some(pos) = text.find("https://").or_else(|| text.find("http://")) {
        if pos > 0 {
            spans.push(Span::styled(text[..pos].to_owned(), base_style));
        }
        let after = &text[pos..];
        let end = after
            .find(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '"' | '\''))
            .unwrap_or(after.len());
        let url_part = after[..end].trim_end_matches(['.', ',', ';', ':']);
        let url_len = url_part.len();
        spans.push(Span::styled(url_part.to_owned(), url_style));
        text = &after[url_len..];
    }
    if !text.is_empty() {
        spans.push(Span::styled(text.to_owned(), base_style));
    }
}

impl ThemePickerModal {
    fn for_theme(theme: Theme) -> Self {
        let idx = Theme::CHOICES.iter().position(|c| *c == theme).unwrap_or(0);
        Self {
            selected: ListState::default().with_selected(Some(idx)),
            list_area: Rect::default(),
        }
    }
}

fn render_deadlines_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &mut DeadlinesModal,
    local_state: &LocalState,
    chrome: Chrome,
) {
    let w = 80.min(area.width.saturating_sub(2)).max(32.min(area.width));
    let h = 18
        .min(area.height.saturating_sub(2))
        .max(8.min(area.height));
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let block = Block::bordered()
        .title(" Upcoming Deadlines ")
        .style(chrome.panel())
        .border_style(Style::new().fg(chrome.accent));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let [list_rect, help_rect] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);

    if modal.loading {
        frame.render_widget(
            Paragraph::new("Fetching assignment deadlines from Moodle...")
                .style(Style::new().fg(chrome.muted).bg(chrome.panel)),
            list_rect,
        );
    } else if modal.items.is_empty() {
        frame.render_widget(
            Paragraph::new("No upcoming assignment deadlines found.")
                .style(Style::new().fg(chrome.muted).bg(chrome.panel)),
            list_rect,
        );
    } else {
        let row_width = usize::from(list_rect.width).saturating_sub(1);
        let items: Vec<ListItem<'static>> = modal
            .items
            .iter()
            .map(|item| {
                let done = local_state.is_module_done(item.cmid);
                let check = if done { "✓ " } else { "  " };
                let title_style = if done {
                    Style::new()
                        .fg(chrome.muted)
                        .add_modifier(Modifier::CROSSED_OUT)
                } else {
                    Style::new().fg(chrome.text)
                };
                let right = format!(
                    "{} · {}",
                    dates::format_unix_date(item.due_date),
                    dates::format_relative_due(item.due_date)
                );
                let line = right_aligned_line(
                    vec![
                        Span::styled(check, Style::new().fg(chrome.accent)),
                        Span::styled(
                            format!("[{}] ", item.course_shortname),
                            Style::new().fg(chrome.accent),
                        ),
                        Span::styled(item.name.clone(), title_style),
                    ],
                    Span::styled(right, Style::new().fg(chrome.muted)),
                    row_width,
                );
                ListItem::new(line).style(chrome.panel())
            })
            .collect();
        let list = List::new(items)
            .style(chrome.panel())
            .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));
        frame.render_stateful_widget(list, list_rect, &mut modal.selected);
    }

    frame.render_widget(
        Paragraph::new("↑↓ Select   Enter Jump to assignment   Esc Close")
            .style(Style::new().fg(chrome.muted).bg(chrome.panel)),
        help_rect,
    );
}

fn render_help_modal(frame: &mut Frame, area: Rect, chrome: Chrome) {
    let w = 74.min(area.width.saturating_sub(2)).max(36.min(area.width));
    let h = 24
        .min(area.height.saturating_sub(2))
        .max(12.min(area.height));
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let block = Block::bordered()
        .title(" Noodle Keybindings ")
        .style(chrome.panel())
        .border_style(Style::new().fg(chrome.accent));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let rows: &[(&str, &str)] = &[
        ("Navigation", ""),
        (
            "  ↑/↓, k/j",
            "Move selection or scroll (↑ from top opens search)",
        ),
        ("  ←/→, h/l, Tab", "Switch panes / step back from views"),
        (
            "  Enter / Space",
            "Open item, fold/unfold section or semester",
        ),
        ("  z / Z", "Collapse all / expand all in focused pane"),
        ("  /", "Search courses or filter items in current course"),
        ("Files, Links & Activities", ""),
        (
            "  d / D",
            "Download file, folder, or week (D = all in detail view)",
        ),
        ("  o", "Open file or activity externally via xdg-open"),
        ("  i", "Open section description reader"),
        (
            "  g",
            "Open links / download file links in description, page, post, task",
        ),
        ("  u", "Show upcoming assignment deadlines across courses"),
        ("Local Study Tools", ""),
        ("  x", "Mark / unmark entry or entire week as done"),
        (
            "  m",
            "Set weekly marks (earned/max) and auto-sum course pts",
        ),
        (
            "  a / Delete",
            "Attach local file (.typ/.tex/pdf) / unlink local file",
        ),
        ("  c", "Compile attached .typ (typst) or .tex (pdflatex)"),
        (
            "  e / v",
            "Edit local file in $EDITOR / preview source inline",
        ),
        (
            "  p / P",
            "Open (or link) companion .pdf / change or unlink .pdf",
        ),
        ("General", ""),
        ("  r / H", "Force refresh Moodle / toggle archived courses"),
        (
            "  t / ? / q",
            "Theme, app & course directory settings / this help / quit",
        ),
    ];

    let lines: Vec<Line> = rows
        .iter()
        .map(|(key, desc)| {
            if desc.is_empty() {
                Line::from(Span::styled(
                    *key,
                    Style::new().fg(chrome.accent).add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!("{key:<18}"), Style::new().fg(chrome.accent)),
                    Span::styled(*desc, Style::new().fg(chrome.text)),
                ])
            }
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).style(chrome.panel()), inner);
}

fn render_theme_picker_modal(
    frame: &mut Frame,
    area: Rect,
    picker: &mut ThemePickerModal,
    chrome: Chrome,
) {
    let w = 52.min(area.width.saturating_sub(2)).max(28.min(area.width));
    let h = ((Theme::CHOICES.len() as u16) + 5)
        .min(area.height.saturating_sub(2))
        .max(8.min(area.height));
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let block = Block::bordered()
        .title(" Choose your theme ")
        .style(chrome.panel())
        .border_style(Style::new().fg(chrome.accent));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let [intro_rect, list_rect, help_rect] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    picker.list_area = list_rect;

    frame.render_widget(
        Paragraph::new("Pick a terminal theme (live preview, change anytime with t):")
            .style(Style::new().fg(chrome.muted).bg(chrome.panel))
            .wrap(Wrap { trim: true }),
        intro_rect,
    );

    let row_width = usize::from(list_rect.width).saturating_sub(1);
    let items: Vec<ListItem<'static>> = Theme::CHOICES
        .iter()
        .map(|theme| {
            let preview = theme.chrome();
            let name_span = Span::styled(theme.name(), Style::new().fg(chrome.text));
            let swatch_width = 8usize;
            let name_w = name_span.width();
            let gap = row_width.saturating_sub(name_w + swatch_width).max(1);
            let line = Line::from(vec![
                name_span,
                Span::raw(" ".repeat(gap)),
                Span::styled("██", Style::new().fg(preview.canvas)),
                Span::styled("██", Style::new().fg(preview.panel)),
                Span::styled("██", Style::new().fg(preview.selected)),
                Span::styled("██", Style::new().fg(preview.accent)),
            ]);
            ListItem::new(line).style(chrome.panel())
        })
        .collect();

    let list = List::new(items)
        .style(chrome.panel())
        .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));
    frame.render_stateful_widget(list, list_rect, &mut picker.selected);

    frame.render_widget(
        Paragraph::new("↑↓ Preview   Enter Confirm")
            .style(Style::new().fg(chrome.muted).bg(chrome.panel)),
        help_rect,
    );
}

fn render_link_picker_modal(
    frame: &mut Frame,
    area: Rect,
    picker: &mut LinkPickerModal,
    chrome: Chrome,
) {
    let w = 78.min(area.width.saturating_sub(2)).max(28.min(area.width));
    let h = ((picker.links.len() as u16) + 4)
        .min(16)
        .min(area.height.saturating_sub(2))
        .max(6.min(area.height));
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let title = format!(" Open link or file ({}) ", picker.links.len());
    let block = Block::bordered()
        .title(title)
        .style(chrome.panel())
        .border_style(Style::new().fg(chrome.accent));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let [list_rect, help_rect] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);

    let row_width = usize::from(list_rect.width).saturating_sub(1);
    let items: Vec<ListItem<'static>> = picker
        .links
        .iter()
        .enumerate()
        .map(|(idx, link)| {
            let num = if idx < 9 {
                format!("{} ", idx + 1)
            } else {
                "  ".to_owned()
            };
            let is_file = moodle::is_file_url(&link.url);
            let kind = if is_file { "FILE" } else { "LINK" };
            let kind_color = if is_file { chrome.accent } else { chrome.muted };
            let marker = if is_file {
                if picker.marked.contains(&idx) {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else {
                "    "
            };
            let right_url = if link.label == link.url {
                String::new()
            } else {
                link.url.clone()
            };
            let line = right_aligned_line(
                vec![
                    Span::styled(num, Style::new().fg(chrome.muted)),
                    Span::styled(marker, Style::new().fg(kind_color)),
                    Span::styled(format!("[{kind}] "), Style::new().fg(kind_color)),
                    Span::styled(
                        link.label.clone(),
                        Style::new()
                            .fg(chrome.accent)
                            .add_modifier(Modifier::UNDERLINED),
                    ),
                ],
                Span::styled(right_url, Style::new().fg(chrome.muted)),
                row_width,
            );
            ListItem::new(line).style(chrome.panel())
        })
        .collect();

    let list = List::new(items)
        .style(chrome.panel())
        .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));
    frame.render_stateful_widget(list, list_rect, &mut picker.selected);

    frame.render_widget(
        Paragraph::new("Space Mark  a All  Enter Open  d Download  D All  Esc Close")
            .style(Style::new().fg(chrome.muted).bg(chrome.panel)),
        help_rect,
    );
}

fn render_add_local_modal(frame: &mut Frame, area: Rect, modal: &AddLocalModal, chrome: Chrome) {
    let w = 74.min(area.width.saturating_sub(2)).max(28.min(area.width));
    let h = 8.min(area.height.saturating_sub(2)).max(6.min(area.height));
    let popup = Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let title = match &modal.mode {
        LocalModalMode::AttachFile { section_name, .. } => {
            format!(" Attach local file — {section_name} ")
        }
        LocalModalMode::AttachPdf { entry_name, .. } => {
            format!(" Link companion PDF — {entry_name} ")
        }
        LocalModalMode::SetMarks { section_name, .. } => {
            format!(" Set marks — {section_name} ")
        }
    };
    let field_label = match &modal.mode {
        LocalModalMode::SetMarks { .. } => "Marks: ",
        _ => "Path: ",
    };
    let help_text = match &modal.mode {
        LocalModalMode::SetMarks { .. } => "Enter Save   Ctrl+U Clear   Esc Cancel",
        _ => "Tab Complete   Enter Attach   Ctrl+U Clear   Esc Cancel",
    };
    let block = Block::bordered()
        .title(title)
        .style(chrome.panel())
        .border_style(Style::new().fg(chrome.accent));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let [input_rect, hint_rect, help_rect] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    let line = Line::from(vec![
        Span::styled(field_label, Style::new().fg(chrome.accent)),
        Span::styled(format!("{}_", modal.input), Style::new().fg(chrome.text)),
    ]);
    frame.render_widget(Paragraph::new(line).style(chrome.panel()), input_rect);

    frame.render_widget(
        Paragraph::new(modal.hint.as_str())
            .style(Style::new().fg(chrome.muted).bg(chrome.panel))
            .wrap(Wrap { trim: true }),
        hint_rect,
    );

    frame.render_widget(
        Paragraph::new(help_text).style(Style::new().fg(chrome.muted).bg(chrome.panel)),
        help_rect,
    );
}

fn complete_local_path(input: &mut String, hint: &mut String) {
    let expanded = paths::expand_tilde(input);
    let (dir, prefix) = if input.ends_with('/') {
        (expanded, String::new())
    } else {
        let dir = expanded
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let prefix = expanded
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        (dir, prefix)
    };

    let Ok(entries) = fs::read_dir(&dir) else {
        *hint = format!("Directory not found: {}", dir.display());
        return;
    };

    let mut matches: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && (!name.starts_with('.') || prefix.starts_with('.')) {
                let is_dir = entry.file_type().ok().is_some_and(|ft| ft.is_dir());
                Some((name, is_dir))
            } else {
                None
            }
        })
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0));

    if matches.is_empty() {
        *hint = "No matching files".into();
        return;
    }

    let base_prefix = match input.rfind('/') {
        Some(idx) => &input[..=idx],
        None => "",
    }
    .to_owned();

    if matches.len() == 1 {
        let (name, is_dir) = &matches[0];
        *input = format!("{base_prefix}{name}{}", if *is_dir { "/" } else { "" });
        hint.clear();
        return;
    }

    let common = longest_common_prefix(&matches);
    if common.len() > prefix.len() {
        *input = format!("{base_prefix}{common}");
    }
    let preview: Vec<String> = matches
        .iter()
        .take(5)
        .map(|(n, is_dir)| if *is_dir { format!("{n}/") } else { n.clone() })
        .collect();
    let suffix = if matches.len() > 5 { " …" } else { "" };
    *hint = format!("Matches: {}{suffix}", preview.join("  "));
}

fn longest_common_prefix(items: &[(String, bool)]) -> String {
    let Some((first, _)) = items.first() else {
        return String::new();
    };
    let mut prefix = first.clone();
    for (item, _) in &items[1..] {
        while !item.starts_with(&prefix) {
            prefix.pop();
        }
    }
    prefix
}

fn open_in_editor(guard: &mut TerminalGuard, path: &Path) -> Result<(), String> {
    let editor = env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".into());

    let _ = disable_raw_mode();
    let _ = execute!(
        guard.terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = guard.terminal.show_cursor();

    let status = Command::new(&editor).arg(path).status();

    let _ = enable_raw_mode();
    let _ = execute!(
        guard.terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    );
    let _ = guard.terminal.clear();

    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("{editor} exited with {s}")),
        Err(err) => Err(format!("failed to launch {editor}: {err}")),
    }
}

pub async fn run(mut app: App) -> Result<(), String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("noodle requires an interactive terminal".into());
    }

    let mut guard = TerminalGuard::enter().map_err(|err| err.to_string())?;
    app.set_picker(preview::init_picker());
    let mut events = EventStream::new();
    app.start_initial_refresh();

    loop {
        if let Some(editor_path) = app.take_pending_editor() {
            match open_in_editor(&mut guard, &editor_path) {
                Ok(()) => {
                    // Refresh inline text preview if we were viewing that file.
                    if let ContentView::TextPreview { path, content, .. } = &mut app.view
                        && *path == editor_path
                        && let Ok(updated) = fs::read_to_string(&editor_path)
                    {
                        *content = updated;
                    }
                    app.status = format!("Returned from editor ({})", editor_path.display());
                    app.refresh_companion_pdf_for_path(&editor_path);
                }
                Err(err) => app.status = err,
            }
            events = EventStream::new();
        }

        guard
            .terminal
            .draw(|frame| app.render(frame))
            .map_err(|err| err.to_string())?;

        if app.should_quit {
            break;
        }

        tokio::select! {
            maybe_event = events.next() => {
                let Some(next_event) = maybe_event else { break; };
                match next_event.map_err(|err| err.to_string())? {
                    Event::Key(key) => app.handle_key(key),
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    Event::Resize(..) => {}
                    _ => {}
                }
            }
            maybe_bg = app.bg_rx.recv() => {
                if let Some(msg) = maybe_bg {
                    app.handle_bg_message(msg);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_with_ellipsis_handles_unicode_and_narrow_widths() {
        assert_eq!(truncate_with_ellipsis("Hello", 10), "Hello");
        assert_eq!(
            truncate_with_ellipsis("Algorytmy i Struktury", 10),
            "Algorytmy…"
        );
        assert_eq!(truncate_with_ellipsis("Zażółć gęślą", 6), "Zażół…");
        assert_eq!(truncate_with_ellipsis("abc", 1), "…");
        assert_eq!(truncate_with_ellipsis("abc", 0), "");
    }

    #[test]
    fn right_aligned_line_preserves_right_column_on_truncation() {
        let line = right_aligned_line(
            vec![Span::raw("A very long lecture title that overflows")],
            Span::raw("(1.8 MiB)"),
            25,
        );
        let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(rendered.ends_with("(1.8 MiB)"));
        assert!(rendered.contains('…'));
    }
}
