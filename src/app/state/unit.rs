use std::{collections::HashMap, io::Result};

use ratatui::widgets::ListState;
use tokio::spawn;

use crate::{
    app::{
        state::context::{App, FilterMenu, UnitSelectionKey, ViewMode},
        utils::build_override_template,
    },
    models::{
        AppInternalEvent, EditRequest, EditReview, PrivilegedAction, UnitAction, UnitActiveState,
        UnitEditMode, UnitEnablementState, UnitInfo, UnitLoadState, UnitScope,
    },
    systemd::dbus::fetch_units_from_scope,
};

#[derive(Default)]
pub struct UnitListState {
    pub units: Vec<UnitInfo>,
    pub filtered_indices: Vec<usize>,
    pub state: ListState,
    pub selected_key: UnitSelectionKey,
    pub type_filter: Option<String>,
    pub active_filter: Option<UnitActiveState>,
    pub enablement_filter: Option<UnitEnablementState>,
    pub load_filter: Option<UnitLoadState>,
    pub scope_filter: Option<UnitScope>,
    pub open_filter_menu: Option<FilterMenu>,
    pub refreshing: bool,
    pub refresh_pending: bool,
}

impl UnitListState {
    pub fn select_index(&mut self, index: Option<usize>) {
        self.state.select(index);
        self.selected_key = index
            .and_then(|i| self.filtered_indices.get(i).copied())
            .and_then(|unit_index| self.units.get(unit_index))
            .map(|unit| UnitSelectionKey {
                name: unit.name.clone(),
                scope: unit.scope,
                path: unit.path.to_string(),
            })
            .unwrap_or_default();
    }

    pub fn move_selection(&mut self, delta: i32) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let i = match self.state.selected() {
            Some(i) => {
                let next = i as i32 + delta;
                if next < 0 {
                    0
                } else if next >= self.filtered_indices.len() as i32 {
                    self.filtered_indices.len() - 1
                } else {
                    next as usize
                }
            }
            None => 0,
        };
        self.select_index(Some(i));
    }
}

impl App {
    pub fn enter_unit_list_view(&mut self) {
        self.view_mode = ViewMode::UnitList;
        self.search.clear();
        self.update_filter(false);
        self.log_view.clear_visual_modes();
        self.file_view.search_match = None;
    }

    pub fn refresh_units(&mut self) {
        if self.unit_list.refreshing {
            self.unit_list.refresh_pending = true;
            return;
        }
        self.unit_list.refreshing = true;
        let tx = self.internal_tx.clone();
        spawn(async move {
            let load_scope = |scope| {
                let tx = tx.clone();
                fetch_units_from_scope(scope, move |units, files_resolved| {
                    let tx = tx.clone();
                    async move {
                        tx.send(AppInternalEvent::UnitScopeUpdated {
                            scope,
                            units,
                            files_resolved,
                        })
                        .await
                        .is_ok()
                    }
                })
            };
            let (global, session) = tokio::join!(
                load_scope(UnitScope::Global),
                load_scope(UnitScope::Session),
            );
            let error = match (global, session) {
                (Err(global), Err(session)) => Some(format!(
                    "Failed to load system units ({global}) and user units ({session})"
                )),
                _ => None,
            };
            let _ = tx.send(AppInternalEvent::UnitRefreshFinished(error)).await;
        });
    }

    pub fn update_unit_scope(
        &mut self,
        scope: UnitScope,
        mut units: Vec<UnitInfo>,
        files_resolved: bool,
    ) {
        if !files_resolved {
            let previous: HashMap<_, _> = self
                .unit_list
                .units
                .iter()
                .filter(|unit| unit.scope == scope)
                .map(|unit| ((unit.name.as_str(), &unit.path), unit))
                .collect();
            for unit in &mut units {
                if let Some(old) = previous.get(&(unit.name.as_str(), &unit.path)) {
                    unit.enablement_state = old.enablement_state;
                    unit.fragment_path.clone_from(&old.fragment_path);
                }
            }
        }

        self.unit_list.units.retain(|unit| unit.scope != scope);
        match scope {
            UnitScope::Global => {
                self.unit_list.units.splice(..0, units);
            }
            UnitScope::Session => self.unit_list.units.extend(units),
        }

        if self.view_mode == ViewMode::UnitList {
            self.update_filter(false);
        }
    }

    pub fn matches_filter_value(selected: Option<&str>, actual: &str) -> bool {
        match selected {
            Some(expected) => expected == actual,
            None => true,
        }
    }

    pub fn finish_edit_request(&mut self, request: EditRequest, edited_content: String) {
        if edited_content == request.initial_content {
            return;
        }

        self.file_view.content = edited_content.clone();
        self.file_view.path = request.mode.draft_label(&request.unit_name);
        self.file_view.scroll_y = 0;
        self.pending_edit_review = Some(EditReview {
            unit_name: request.unit_name.clone(),
            scope: request.scope,
            mode: request.mode,
            edited_content,
            restore_content: request.restore_content,
            restore_path: request.restore_path,
        });
    }

    pub fn get_selected_unit(&self) -> Option<&UnitInfo> {
        let key = &self.unit_list.selected_key;
        if key == &UnitSelectionKey::default() {
            return None;
        }
        self.unit_list.units.iter().find(|unit| {
            unit.name == key.name && unit.scope == key.scope && unit.path.to_string() == key.path
        })
    }

    pub fn build_edit_request(&self, mode: UnitEditMode) -> Option<EditRequest> {
        let unit = self.get_selected_unit()?;
        let initial_content = match mode {
            UnitEditMode::Override => build_override_template(&unit.name, &self.file_view.path),
            UnitEditMode::Full => self.file_view.content.clone(),
        };

        Some(EditRequest {
            unit_name: unit.name.clone(),
            scope: unit.scope,
            mode,
            initial_content,
            restore_content: self.file_view.content.clone(),
            restore_path: self.file_view.path.clone(),
        })
    }

    pub async fn trigger_selected_unit_command(&mut self, action: UnitAction) -> Result<()> {
        if let Some(unit) = self.get_selected_unit() {
            if !action.is_applicable_to(unit) {
                return Ok(());
            }
            self.start_embedded_auth(PrivilegedAction::UnitCommand {
                unit_name: unit.name.clone(),
                scope: unit.scope,
                action,
            })
            .await?;
        }
        Ok(())
    }

    pub fn restore_selection(&mut self, selected_unit_key: Option<&UnitSelectionKey>) {
        if let Some(unit_key) = selected_unit_key
            && let Some(index) = self
                .unit_list
                .filtered_indices
                .iter()
                .position(|&unit_index| {
                    let unit = &self.unit_list.units[unit_index];
                    unit.name == unit_key.name
                        && unit.scope == unit_key.scope
                        && unit.path.to_string() == unit_key.path
                })
        {
            self.unit_list.select_index(Some(index));
            return;
        }

        if self.unit_list.filtered_indices.is_empty() {
            self.unit_list.select_index(None);
        } else {
            let max = self.unit_list.filtered_indices.len().saturating_sub(1);
            let current = self.unit_list.state.selected().unwrap_or(0);
            self.unit_list.select_index(Some(current.min(max)));
        }
    }

    pub fn selected_unit_index(&self) -> Option<usize> {
        self.unit_list
            .state
            .selected()
            .filter(|&index| index < self.unit_list.filtered_indices.len())
    }

    pub fn discard_edit_review(&mut self) {
        if let Some(review) = self.pending_edit_review.take() {
            self.file_view.content = review.restore_content;
            self.file_view.path = review.restore_path;
            self.file_view.scroll_y = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use zbus::zvariant::OwnedObjectPath;

    use crate::models::{EditRequest, UnitEditMode, UnitInfo};

    fn test_app(units: Vec<UnitInfo>) -> App {
        let (tx, _rx) = mpsc::channel(1);
        let mut app = App::blank(tx);
        app.unit_list.units = units;
        app.is_loading = false;
        app
    }

    fn unit(
        name: &str,
        description: &str,
        load_state: UnitLoadState,
        active_state: UnitActiveState,
        enablement_state: UnitEnablementState,
        path: &str,
    ) -> UnitInfo {
        UnitInfo {
            name: name.to_string(),
            description: description.to_string(),
            scope: UnitScope::Global,
            load_state,
            active_state,
            enablement_state,
            can_reload: false,
            sub_state: active_state.to_string(),
            path: OwnedObjectPath::try_from(path).unwrap(),
            fragment_path: format!("/etc/systemd/system/{name}"),
        }
    }

    #[test]
    fn finish_edit_request_creates_review_and_discard_restores_preview() {
        let mut app = test_app(vec![unit(
            "ssh.service",
            "Secure Shell",
            UnitLoadState::Loaded,
            UnitActiveState::Active,
            UnitEnablementState::Enabled,
            "/test/unit/ssh",
        )]);
        app.file_view.content = "[Service]\nExecStart=/usr/bin/ssh\n".to_string();
        app.file_view.path = "/usr/lib/systemd/system/ssh.service".to_string();

        app.finish_edit_request(
            EditRequest {
                unit_name: "ssh.service".to_string(),
                scope: UnitScope::Global,
                mode: UnitEditMode::Override,
                initial_content: "# draft\n".to_string(),
                restore_content: app.file_view.content.clone(),
                restore_path: app.file_view.path.clone(),
            },
            "[Service]\nEnvironment=DEBUG=1\n".to_string(),
        );

        assert!(app.pending_edit_review.is_some());
        assert_eq!(app.file_view.path, "Draft Override: ssh.service");

        app.discard_edit_review();

        assert!(app.pending_edit_review.is_none());
        assert_eq!(app.file_view.path, "/usr/lib/systemd/system/ssh.service");
        assert_eq!(app.file_view.content, "[Service]\nExecStart=/usr/bin/ssh\n");
    }

    #[test]
    fn select_index_tracks_selected_unit_key() {
        let mut app = test_app(vec![
            unit(
                "alpha.service",
                "Alpha",
                UnitLoadState::Loaded,
                UnitActiveState::Active,
                UnitEnablementState::Enabled,
                "/test/unit/alpha",
            ),
            unit(
                "beta.service",
                "Beta",
                UnitLoadState::Loaded,
                UnitActiveState::Active,
                UnitEnablementState::Enabled,
                "/test/unit/beta",
            ),
        ]);

        app.unit_list.filtered_indices = vec![0, 1];
        app.unit_list.select_index(Some(1));

        assert_eq!(app.unit_list.selected_key.name, "beta.service");
        assert_eq!(app.unit_list.selected_key.scope, UnitScope::Global);
        assert_eq!(app.unit_list.selected_key.path, "/test/unit/beta");
        assert_eq!(
            app.get_selected_unit().map(|unit| unit.name.as_str()),
            Some("beta.service")
        );
    }

    #[test]
    fn scope_updates_keep_selection_and_previous_file_metadata_until_hydrated() {
        let mut global = unit(
            "shared.service",
            "System service",
            UnitLoadState::Loaded,
            UnitActiveState::Active,
            UnitEnablementState::Enabled,
            "/test/unit/shared",
        );
        let mut session = global.clone();
        session.scope = UnitScope::Session;
        let mut app = test_app(vec![global.clone(), session]);
        app.update_filter(true);
        app.unit_list.select_index(Some(0));

        let file_path = std::mem::take(&mut global.fragment_path);
        global.enablement_state = UnitEnablementState::Unknown;
        app.update_unit_scope(UnitScope::Global, vec![global.clone()], false);

        let selected = app.get_selected_unit().unwrap();
        assert_eq!(app.unit_list.units.len(), 2);
        assert_eq!(app.unit_list.state.selected(), Some(0));
        assert_eq!(selected.scope, UnitScope::Global);
        assert_eq!(selected.fragment_path, file_path);
        assert_eq!(selected.enablement_state, UnitEnablementState::Enabled);

        global.enablement_state = UnitEnablementState::Disabled;
        global.can_reload = true;
        app.update_unit_scope(UnitScope::Global, vec![global], true);

        let selected = app.get_selected_unit().unwrap();
        assert_eq!(selected.scope, UnitScope::Global);
        assert_eq!(selected.enablement_state, UnitEnablementState::Disabled);
        assert!(selected.fragment_path.is_empty());
        assert!(selected.can_reload);
    }
}
