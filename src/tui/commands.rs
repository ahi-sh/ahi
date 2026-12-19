use ahi_widgets::{Clear, List, ListItem, ListState, Paragraph};
use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::Line;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandContext {
    Chat,
    Models,
    Catalog,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommonAction {
    Gateway,
    Models,
    Catalog,
    Login,
    Quit,
}

pub(crate) struct CommandDefinition {
    pub(crate) command: &'static str,
    label: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
    action: Option<CommonAction>,
    contexts: &'static [CommandContext],
}

const COMMON_CONTEXTS: &[CommandContext] = &[
    CommandContext::Chat,
    CommandContext::Models,
    CommandContext::Catalog,
];
const CHAT_CONTEXTS: &[CommandContext] = &[CommandContext::Chat];

const COMMANDS: &[CommandDefinition] = &[
    CommandDefinition {
        command: "/gateway",
        label: "Add gateway",
        description: "Discover gateway by URL",
        aliases: &[],
        action: Some(CommonAction::Gateway),
        contexts: COMMON_CONTEXTS,
    },
    CommandDefinition {
        command: "/models",
        label: "Choose model",
        description: "Use a saved model",
        aliases: &["/model"],
        action: Some(CommonAction::Models),
        contexts: COMMON_CONTEXTS,
    },
    CommandDefinition {
        command: "/catalog",
        label: "Browse catalog",
        description: "Add or remove available models",
        aliases: &[],
        action: Some(CommonAction::Catalog),
        contexts: COMMON_CONTEXTS,
    },
    CommandDefinition {
        command: "/login",
        label: "OpenAI sign-in",
        description: "Sign in with ChatGPT (OpenAI)",
        aliases: &[],
        action: Some(CommonAction::Login),
        contexts: COMMON_CONTEXTS,
    },
    CommandDefinition {
        command: "/quit",
        label: "Quit ahi",
        description: "Close the application",
        aliases: &["/exit"],
        action: Some(CommonAction::Quit),
        contexts: COMMON_CONTEXTS,
    },
    CommandDefinition {
        command: "/mode",
        label: "Execution mode",
        description: "Choose built-in Plan, Trusted, Full Access, or a workspace mode",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/mode revoke",
        label: "Revoke workspace trust",
        description: "Forget workspace trust and select Plan for the next turn",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/profile",
        label: "Prompt and sampling profile",
        description: "Choose a named profile or restore automatic bindings",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/task",
        label: "Task binding",
        description: "Select a task label for this model and mode",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/function",
        label: "Task function",
        description: "Choose a function for the current task",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/workers",
        label: "Worker tasks",
        description: "List delegated worker sessions and statuses",
        aliases: &["/tasks"],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/worker cancel",
        label: "Cancel worker",
        description: "Explicitly cancel a worker task by id, session, or label",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking default",
        label: "Thinking: default",
        description: "Use the server's configured reasoning setting",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking off",
        label: "Thinking: off",
        description: "Request no thinking when supported",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking minimal",
        label: "Thinking: minimal",
        description: "Minimal reasoning",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking low",
        label: "Thinking: low",
        description: "Low reasoning",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking medium",
        label: "Thinking: medium",
        description: "Medium reasoning",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking high",
        label: "Thinking: high",
        description: "High reasoning",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/thinking max",
        label: "Thinking: max",
        description: "Maximum reasoning on models that advertise max",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/mouse on",
        label: "Mouse controls: on",
        description: "Select and copy in ahi",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/mouse off",
        label: "Native text selection",
        description: "Use terminal selection",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/select",
        label: "Keyboard selection",
        description: "Select transcript text with vi keys (Ctrl+S)",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/copy raw",
        label: "Copy: raw markdown",
        description: "Selections copy the model's source text (Y always does)",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/copy rendered",
        label: "Copy: rendered text",
        description: "Selections copy text as drawn",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/clock utc",
        label: "Clock: UTC",
        description: "Turn footers show UTC with a Z",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/clock local",
        label: "Clock: local",
        description: "Turn footers show local time",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/editor",
        label: "Editor for clicked files",
        description: "/editor code|cursor|zed|subl or an argv template",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/plain",
        label: "Plain text",
        description: "Stop rendering markdown (/markdown resumes)",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
    CommandDefinition {
        command: "/clear",
        label: "Clear conversation",
        description: "Remove the current transcript",
        aliases: &[],
        action: None,
        contexts: CHAT_CONTEXTS,
    },
];

pub(crate) fn common_action(input: &str) -> Option<CommonAction> {
    COMMANDS
        .iter()
        .find(|entry| entry.command == input.trim() || entry.aliases.contains(&input.trim()))
        .and_then(|entry| entry.action)
}

#[derive(Default)]
pub(crate) struct CommandMenu {
    pub(crate) profiles: Vec<String>,
    pub(crate) thinking: crate::chat::thinking::Choices,
    pub(crate) selected: usize,
    pub(crate) dismissed: bool,
    pub(crate) navigated: bool,
}

impl CommandMenu {
    pub(crate) fn reset(&mut self) {
        self.selected = 0;
        self.dismissed = false;
        self.navigated = false;
    }

    pub(crate) fn matching(&self, input: &str, context: CommandContext) -> Vec<(&str, &str)> {
        if context == CommandContext::Chat
            && (input.starts_with("/profile ")
                || input.starts_with("/task ")
                || input.starts_with("/function "))
        {
            return self
                .profiles
                .iter()
                .filter(|name| name.starts_with(input))
                .map(|name| {
                    (
                        name.as_str(),
                        if name == "/function @auto" {
                            "Clear function"
                        } else if name.ends_with(" @auto") {
                            "Use bindings"
                        } else if name.starts_with("/function ") {
                            "Use function"
                        } else if name.starts_with("/task ") {
                            "Use task"
                        } else {
                            "Use profile"
                        },
                    )
                })
                .collect();
        }
        if !input.starts_with('/') || input.contains('\n') {
            return Vec::new();
        }
        let query = input.trim_start_matches('/').to_lowercase();
        let applicable = |entry: &&CommandDefinition| {
            entry.contexts.contains(&context)
                && entry
                    .command
                    .strip_prefix("/thinking ")
                    .is_none_or(|level| self.thinking.visible(level))
        };
        let spelling_matches = |entry: &&CommandDefinition| {
            entry.command.trim_start_matches('/').starts_with(&query)
                || entry
                    .aliases
                    .iter()
                    .any(|alias| alias.trim_start_matches('/').starts_with(&query))
        };
        let matches: Vec<_> = COMMANDS
            .iter()
            .filter(applicable)
            .filter(spelling_matches)
            .map(|entry| (entry.command, entry.label))
            .collect();
        if !matches.is_empty() {
            return matches;
        }
        COMMANDS
            .iter()
            .filter(applicable)
            .filter(|entry| {
                entry.label.to_lowercase().starts_with(&query)
                    || entry.description.to_lowercase().starts_with(&query)
            })
            .map(|entry| (entry.command, entry.label))
            .collect()
    }

    pub(crate) fn navigate(&mut self, input: &str, context: CommandContext, delta: isize) -> bool {
        let count = self.matching(input, context).len();
        if self.dismissed || count == 0 {
            return false;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(count as isize) as usize;
        self.navigated = true;
        true
    }

    pub(crate) fn chosen(&self, input: &str, context: CommandContext) -> Option<&str> {
        if self.dismissed {
            return None;
        }
        if !self.navigated && common_action(input).is_some() {
            return None;
        }
        let matches = self.matching(input, context);
        matches
            .get(self.selected.min(matches.len().saturating_sub(1)))
            .map(|entry| entry.0)
    }

    pub(crate) fn draw(
        &self,
        frame: &mut ratatui_core::terminal::Frame,
        area: Rect,
        input: &str,
        context: CommandContext,
        status: &str,
    ) {
        let commands = self.matching(input, context);
        if self.dismissed || commands.is_empty() || area.width < 4 || area.height < 3 {
            return;
        }
        let height = (commands.len() as u16 + 2).min(area.height).min(8);
        let popup = Rect::new(area.x, area.bottom() - height, area.width.min(80), height);
        let items = commands
            .iter()
            .map(|entry| {
                let mut line = format!("{:<19} {}", entry.0, entry.1);
                if entry.0 == "/thinking default" {
                    if let Some(level) = self.thinking.default_level() {
                        line.push_str(&format!(" ({level})"));
                    }
                }
                ListItem::new(Line::from(line))
            })
            .collect::<Vec<_>>();
        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(45, 65, 85))
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("› ");
        let mut state =
            ListState::default().with_selected(Some(self.selected.min(commands.len() - 1)));
        frame.render_widget(Clear, popup);
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(popup);
        frame.render_widget(
            Paragraph::new("Commands · ↑/↓ select · Enter apply · Esc dismiss")
                .style(Style::default().add_modifier(Modifier::BOLD)),
            rows[0],
        );
        frame.render_stateful_widget(list, rows[1], &mut state);
        frame.render_widget(Paragraph::new(status), rows[2]);
    }
}

pub(crate) enum PickerOutcome {
    Selected(String),
    Back,
    Exit,
}
