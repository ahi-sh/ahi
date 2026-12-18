use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProfileChoice {
    #[default]
    Auto,
    Named(String),
    Task(String),
}

impl ProfileChoice {
    pub(crate) fn from_args(task: Option<&str>, profile: Option<&str>) -> Result<Self> {
        match (task, profile) {
            (None, None) => Ok(Self::Auto),
            (Some(task), None) => Ok(Self::Task(task.into())),
            (None, Some(name)) => Ok(Self::Named(name.into())),
            _ => Err(Error::new("Choose either a task or a profile")),
        }
    }

    fn labels(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Self::Auto => (None, None),
            Self::Task(task) => (Some(task), None),
            Self::Named(name) => (None, Some(name)),
        }
    }

    pub(super) fn label(&self) -> String {
        match self {
            Self::Auto => "automatic bindings".into(),
            Self::Task(task) => format!("task {task}"),
            Self::Named(name) => format!("profile {name}"),
        }
    }
}

pub(super) trait ChatBackend: CompletionBackend {
    fn submit_choice(
        &mut self,
        request: ChatRequest,
        choice: &ProfileChoice,
    ) -> Receiver<ResponseEvent>;
}

impl ChatBackend for ChatSession {
    fn submit_choice(
        &mut self,
        request: ChatRequest,
        choice: &ProfileChoice,
    ) -> Receiver<ResponseEvent> {
        let (task, profile) = choice.labels();
        self.submit_selected(request, task.map(str::to_owned), profile.map(str::to_owned))
    }
}

impl ChatScreen {
    pub(super) fn check_choice(&self, choice: &ProfileChoice) -> Result<()> {
        if *choice == ProfileChoice::Auto {
            return Ok(());
        }
        let (task, profile) = choice.labels();
        backend::check_tui_profile(
            &self.state_dir.config,
            &self.selection,
            self.modes.selected.label(),
            task,
            profile,
        )
    }

    pub(super) fn choose_profile(&mut self, choice: ProfileChoice) {
        if let Err(error) = self.check_choice(&choice) {
            self.push_alert(error.to_string());
            return;
        }
        self.push_notice(format!("Next turns use {}", choice.label()));
        self.profile_choice = choice;
    }

    pub(super) fn open_profiles(&mut self, task: bool) {
        let (command, result) = if task {
            (
                "/task",
                backend::tui_tasks(
                    &self.state_dir.config,
                    &self.selection,
                    self.modes.selected.label(),
                ),
            )
        } else {
            ("/profile", backend::profile_names(&self.state_dir.config))
        };
        let names = match result {
            Ok(names) => names,
            Err(error) => {
                self.push_alert(error.to_string());
                return;
            }
        };
        if names.is_empty() {
            self.push_notice(format!("No choices for {command} in profiles.json. Use {command} @auto to restore automatic bindings."));
            return;
        }
        self.settings_menu.profiles = names
            .into_iter()
            .map(|name| format!("{command} {name}"))
            .collect();
        self.settings_menu.profiles.push(format!("{command} @auto"));
        self.push_notice(format!(
            "Current selection · {}",
            self.profile_choice.label()
        ));
        self.input = InputEditor::from_text(&format!("{command} "));
        self.settings_menu.reset();
    }
}
