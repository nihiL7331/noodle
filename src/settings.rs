use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph},
};

use crate::{appearance::Theme, config::Config};

#[derive(Clone, Copy)]
enum Field {
    DefaultTheme,
    CourseTheme,
    DownloadDir,
    CourseDownloadDir,
}

impl Field {
    const ALL: [Self; 4] = [
        Self::DefaultTheme,
        Self::CourseTheme,
        Self::DownloadDir,
        Self::CourseDownloadDir,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::DefaultTheme => "Default theme",
            Self::CourseTheme => "This course theme",
            Self::DownloadDir => "Default download dir",
            Self::CourseDownloadDir => "This course dir",
        }
    }

    fn value(self, config: &Config, course_id: Option<u64>) -> String {
        match self {
            Self::DefaultTheme => config.theme.name().to_owned(),
            Self::CourseTheme => match course_id {
                Some(id) => config
                    .course_themes
                    .get(&id)
                    .map_or("Inherit", |theme| theme.name())
                    .to_owned(),
                None => "No course selected".to_owned(),
            },
            Self::DownloadDir => config.display_download_dir(),
            Self::CourseDownloadDir => config.display_course_download_dir(course_id),
        }
    }
}

pub enum SettingsAction {
    None,
    Close,
    Updated,
}

struct EditState {
    field: Field,
    input: String,
}

pub struct Settings {
    selected: ListState,
    editing: Option<EditState>,
    status: String,
    list_area: Rect,
    pointer: Option<Position>,
}

impl Settings {
    pub fn new() -> Self {
        Self {
            selected: ListState::default().with_selected(Some(0)),
            editing: None,
            status: String::new(),
            list_area: Rect::default(),
            pointer: None,
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        config: &mut Config,
        course_id: Option<u64>,
    ) -> SettingsAction {
        if key.kind != KeyEventKind::Press {
            return SettingsAction::None;
        }

        if let Some(edit) = &mut self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = None;
                    self.status.clear();
                }
                KeyCode::Enter => {
                    let field = edit.field;
                    let input = edit.input.clone();
                    self.editing = None;
                    let trimmed = input.trim();
                    match field {
                        Field::DownloadDir => {
                            config.download_dir = if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed.to_owned())
                            };
                        }
                        Field::CourseDownloadDir => {
                            if let Some(id) = course_id {
                                config.set_course_download_dir(
                                    id,
                                    (!trimmed.is_empty()).then_some(trimmed),
                                );
                            }
                        }
                        _ => {}
                    }
                    self.persist(config);
                    return SettingsAction::Updated;
                }
                KeyCode::Backspace => {
                    edit.input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    edit.input.clear();
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    edit.input.push(ch);
                }
                _ => {}
            }
            return SettingsAction::None;
        }

        let current = self.selected.selected().unwrap_or(0);
        let field = Field::ALL[current.min(Field::ALL.len() - 1)];

        match key.code {
            KeyCode::Esc | KeyCode::Char('t') | KeyCode::Char('q') => return SettingsAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                let next = current.saturating_sub(1);
                self.selected.select(Some(next));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let next = (current + 1).min(Field::ALL.len() - 1);
                self.selected.select(Some(next));
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if self.cycle(field, -1, config, course_id) {
                    return SettingsAction::Updated;
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if self.cycle(field, 1, config, course_id) {
                    return SettingsAction::Updated;
                }
            }
            KeyCode::Enter => match field {
                Field::DownloadDir => {
                    self.editing = Some(EditState {
                        field,
                        input: config.display_download_dir(),
                    });
                    self.status =
                        "Edit app default path (leave empty for system default), Enter to save"
                            .into();
                }
                Field::CourseDownloadDir => {
                    let Some(id) = course_id else {
                        self.status = "Select a course first to set a per-course directory".into();
                        return SettingsAction::None;
                    };
                    self.editing = Some(EditState {
                        field,
                        input: config.course_download_dir_input(id).unwrap_or_default(),
                    });
                    self.status =
                        "Edit course path (leave empty to inherit app default), Enter to save"
                            .into();
                }
                _ => {
                    if self.cycle(field, 1, config, course_id) {
                        return SettingsAction::Updated;
                    }
                }
            },
            _ => {}
        }
        SettingsAction::None
    }

    pub fn mouse(
        &mut self,
        event: MouseEvent,
        config: &mut Config,
        course_id: Option<u64>,
    ) -> SettingsAction {
        let pos = Position::new(event.column, event.row);
        self.pointer = Some(pos);
        if self.editing.is_some() || !self.list_area.contains(pos) {
            return SettingsAction::None;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let index = self.selected.offset() + usize::from(pos.y - self.list_area.y);
                if index >= Field::ALL.len() {
                    return SettingsAction::None;
                }
                if self.selected.selected() == Some(index) {
                    return self.key(
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        config,
                        course_id,
                    );
                }
                self.selected.select(Some(index));
            }
            MouseEventKind::ScrollUp => {
                return self.key(
                    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                    config,
                    course_id,
                );
            }
            MouseEventKind::ScrollDown => {
                return self.key(
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    config,
                    course_id,
                );
            }
            _ => {}
        }
        SettingsAction::None
    }

    fn cycle(
        &mut self,
        field: Field,
        delta: isize,
        config: &mut Config,
        course_id: Option<u64>,
    ) -> bool {
        match field {
            Field::DefaultTheme => {
                config.theme = config.theme.step(delta);
                config.theme_configured = true;
                self.persist(config);
                true
            }
            Field::CourseTheme => {
                let Some(id) = course_id else {
                    self.status = "Select a course first to set a per-course theme".into();
                    return false;
                };
                // Cycle through None (Inherit) + Theme::CHOICES
                let choices_len = Theme::CHOICES.len() + 1;
                let current_idx = match config.course_themes.get(&id).copied() {
                    None => 0usize,
                    Some(theme) => Theme::CHOICES
                        .iter()
                        .position(|c| *c == theme)
                        .map_or(0, |idx| idx + 1),
                };
                let next_idx =
                    (current_idx as isize + delta).rem_euclid(choices_len as isize) as usize;
                if next_idx == 0 {
                    config.course_themes.remove(&id);
                } else {
                    config
                        .course_themes
                        .insert(id, Theme::CHOICES[next_idx - 1]);
                }
                self.persist(config);
                true
            }
            Field::DownloadDir | Field::CourseDownloadDir => false,
        }
    }

    fn persist(&mut self, config: &Config) {
        match config.save() {
            Ok(()) => self.status = "Saved to config.json".into(),
            Err(err) => self.status = format!("Save failed: {err}"),
        }
    }

    pub fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        config: &Config,
        course_id: Option<u64>,
    ) {
        let chrome = config.chrome(course_id);
        let popup = centered_rect(area, 68, 14);
        frame.render_widget(Clear, popup);

        let block = Block::bordered()
            .title(" Settings ")
            .style(chrome.panel())
            .border_style(Style::new().fg(chrome.accent));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);

        let [list_rect, edit_rect, hint_rect] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(2),
            Constraint::Length(1),
        ])
        .areas(inner);
        self.list_area = list_rect;

        let hovered = self.pointer.and_then(|pos| {
            list_rect
                .contains(pos)
                .then(|| self.selected.offset() + usize::from(pos.y - list_rect.y))
        });

        let items: Vec<ListItem> = Field::ALL
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let value = field.value(config, course_id);
                let mut style = chrome.panel();
                if hovered == Some(index) && self.selected.selected() != Some(index) {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                let line = Line::from(vec![
                    Span::styled(
                        format!("{:<22} ", field.label()),
                        Style::new().fg(chrome.muted),
                    ),
                    Span::styled(value, Style::new().fg(chrome.text)),
                ]);
                ListItem::new(line).style(style)
            })
            .collect();

        let list = List::new(items)
            .style(chrome.panel())
            .highlight_style(chrome.selection().add_modifier(Modifier::BOLD));
        frame.render_stateful_widget(list, list_rect, &mut self.selected);

        if let Some(edit) = &self.editing {
            let line = Line::from(vec![
                Span::styled("Path: ", Style::new().fg(chrome.accent)),
                Span::styled(format!("{}_", edit.input), Style::new().fg(chrome.text)),
            ]);
            frame.render_widget(Paragraph::new(line).style(chrome.panel()), edit_rect);
            if !self.status.is_empty() {
                frame.render_widget(
                    Paragraph::new(self.status.as_str())
                        .style(Style::new().fg(chrome.muted).bg(chrome.panel)),
                    hint_rect,
                );
                return;
            }
        } else if !self.status.is_empty() {
            frame.render_widget(
                Paragraph::new(self.status.as_str())
                    .style(Style::new().fg(chrome.accent).bg(chrome.panel)),
                edit_rect,
            );
        }

        let hint = if self.editing.is_some() {
            "Enter Save   Ctrl+U Clear   Esc Cancel"
        } else {
            "↑↓ Select   ←→ Cycle theme   Enter Edit   Esc Close"
        };
        frame.render_widget(
            Paragraph::new(hint).style(Style::new().fg(chrome.muted).bg(chrome.panel)),
            hint_rect,
        );
    }
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width
        .min(area.width.saturating_sub(2))
        .max(24.min(area.width));
    let h = height
        .min(area.height.saturating_sub(2))
        .max(7.min(area.height));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}
