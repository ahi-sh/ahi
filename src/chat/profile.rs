use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProfileChoice {
    pub(super) task: Option<String>,
    pub(super) profile: Option<String>,
}

impl ProfileChoice {
    pub(crate) fn from_args(task: Option<&str>, profile: Option<&str>) -> Self {
        Self {
            task: task.map(str::to_owned),
            profile: profile.map(str::to_owned),
        }
    }

    pub(crate) fn task_name(&self) -> Option<&str> {
        self.task.as_deref()
    }

    pub(super) fn label(&self) -> String {
        let parts = [("profile", &self.profile), ("task", &self.task)]
            .into_iter()
            .filter_map(|(label, name)| name.as_ref().map(|s| format!("{label} {s}")))
            .collect::<Vec<_>>();
        if parts.is_empty() {
            "automatic overrides".into()
        } else {
            parts.join(", ")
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
        self.submit_selected(request, choice.task.clone(), choice.profile.clone())
    }
}

impl ChatScreen {
    pub(super) fn check_choice(&self, choice: &ProfileChoice) -> Result<()> {
        self.check_choice_for(&self.selection, choice)
    }

    pub(super) fn check_choice_for(
        &self,
        selection: &Selection,
        choice: &ProfileChoice,
    ) -> Result<()> {
        if *choice == ProfileChoice::default() {
            return Ok(());
        }
        backend::selected_profile(
            &self.state_dir.config,
            selection,
            (crate::agent::Origin::Tui, self.modes.selected.label()),
            choice.task.as_deref(),
            choice.profile.as_deref(),
        )
        .map(|_| ())
    }

    pub(super) fn choose_profile(&mut self, choice: ProfileChoice) {
        if let Err(error) = self.check_choice(&choice) {
            self.push_alert(error.to_string());
            return;
        }
        self.push_notice(format!("Next turns use {}", choice.label()));
        self.profile_choice = choice;
    }

    pub(super) fn choose_task(&mut self, task: String, backend: &mut dyn ChatBackend) {
        let target = match backend::task_target(&self.state_dir.config, &task) {
            Ok(target) => target,
            Err(error) => {
                self.push_alert(error.to_string());
                return;
            }
        };
        let choice = ProfileChoice {
            task: Some(task),
            profile: self.profile_choice.profile.clone(),
        };
        let target_selection = target
            .model
            .as_deref()
            .map(parse_selection)
            .unwrap_or_else(|| self.selection.clone());
        if let Err(error) = self.check_choice_for(&target_selection, &choice) {
            self.push_alert(error.to_string());
            return;
        }
        if let Some(model) = target.model.as_deref() {
            if !self.choose_model(model, backend) {
                return;
            }
        }
        self.push_notice(format!("Next turns use {}", choice.label()));
        self.profile_choice = choice;
    }

    pub(super) fn open_profiles(&mut self, task: bool) {
        let (command, result) = if task {
            ("/task", backend::task_names(&self.state_dir.config))
        } else {
            ("/profile", backend::profile_names(&self.state_dir.config))
        };
        self.open_selection(command, result);
    }

    fn open_selection(&mut self, command: &str, result: Result<Vec<String>>) {
        let names = match result {
            Ok(names) => names,
            Err(error) => {
                self.push_alert(error.to_string());
                return;
            }
        };
        if names.is_empty() {
            self.push_notice(format!(
                "No choices for {command} in profiles.json. Use {command} @auto to restore automatic overrides."
            ));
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
