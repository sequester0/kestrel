//! Global application services and the profile list model shared by the UI views.

use std::sync::Arc;

use gpui_kit::{App, Context, EventEmitter, Global, Task};
use kestrel_core::{
    AiAssistant, ConnectionProfile, CoreResult, ProfileService, ProviderRegistry, SecretStore,
};
use uuid::Uuid;

use crate::runtime;

/// Long-lived services created once at startup and shared by every view.
pub struct AppServices {
    /// Persistence and secret orchestration for connection profiles.
    pub profiles: Arc<ProfileService>,
    /// Secret backend used to resolve passwords and tokens.
    pub secrets: Arc<dyn SecretStore>,
    /// Registered provider factories. Empty during Phase 0.
    pub providers: Arc<ProviderRegistry>,
    /// AI assistant used by contextual SQL and log actions.
    pub ai: Arc<dyn AiAssistant>,
    /// Warning to surface when a service could not be initialized normally.
    pub startup_warning: Option<String>,
}

impl Global for AppServices {}

impl AppServices {
    /// The services installed by the application entry point.
    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    /// Clones the shares that background tasks need.
    pub fn profile_service(&self) -> Arc<ProfileService> {
        self.profiles.clone()
    }
}

/// Events emitted by [`ProfilesModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfilesEvent {
    /// The profile list or the selection changed.
    Changed,
    /// A connection was selected and a panel should be opened for it.
    Selected(Uuid),
    /// A human readable operation result for the status bar.
    StatusUpdated(StatusMessage),
}

/// Short operation result shown in the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    /// Text to show.
    pub text: String,
    /// Whether the message reports a failure.
    pub is_error: bool,
}

impl StatusMessage {
    /// A successful operation message.
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    /// A failed operation message.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

/// Everything the UI knows about stored connections.
#[derive(Default)]
pub struct ProfilesModel {
    /// Profiles as loaded from the profile store.
    pub profiles: Vec<ConnectionProfile>,
    /// Whether the profile list has been loaded successfully at least once.
    pub loaded: bool,
    /// Error from the last failed load, if any.
    pub load_error: Option<String>,
    /// Currently selected profile.
    pub selected: Option<Uuid>,
    /// Result of the last operation.
    pub last_status: Option<StatusMessage>,
    /// Monotonic sequence bumped on every status change.
    ///
    /// Views key their status animations on this value so an identical message still replays.
    pub status_seq: u64,
}

impl EventEmitter<ProfilesEvent> for ProfilesModel {}

impl ProfilesModel {
    /// Creates a model over an already loaded profile list.
    pub fn new(profiles: Vec<ConnectionProfile>, load_error: Option<String>) -> Self {
        Self {
            profiles,
            loaded: false,
            load_error,
            selected: None,
            last_status: None,
            status_seq: 0,
        }
    }

    /// The profile with the given id, if it is still loaded.
    pub fn profile(&self, id: Uuid) -> Option<&ConnectionProfile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// The currently selected profile.
    pub fn selected_profile(&self) -> Option<&ConnectionProfile> {
        self.selected.and_then(|id| self.profile(id))
    }

    /// Reloads the profile list from the profile store off the UI thread.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let service = AppServices::global(cx).profile_service();
        let task = runtime::spawn_blocking_io(cx, move || service.list());

        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(profiles) => {
                    this.profiles = profiles;
                    this.loaded = true;
                    this.load_error = None;
                    if this
                        .selected
                        .is_some_and(|id| !this.profiles.iter().any(|profile| profile.id == id))
                    {
                        this.selected = None;
                    }
                    cx.emit(ProfilesEvent::Changed);
                    cx.notify();
                }
                Err(err) => {
                    this.load_error = Some(err.to_string());
                    cx.emit(ProfilesEvent::Changed);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Persists a profile, optionally storing a new secret, and reports the outcome.
    ///
    /// The returned task resolves with the save result. A failed save never overwrites the
    /// profile list; a successful one triggers a reload.
    pub fn save(
        &mut self,
        profile: ConnectionProfile,
        new_secret: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<CoreResult<()>> {
        let service = AppServices::global(cx).profile_service();
        let task = runtime::spawn_blocking_io(cx, move || service.save(profile, new_secret));

        cx.spawn(async move |this, cx| {
            let result = task.await;
            match &result {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        this.set_status(StatusMessage::success("Connection saved"), cx);
                        this.reload(cx);
                    });
                }
                Err(err) => {
                    let message = err.to_string();
                    let _ = this.update(cx, |this, cx| {
                        this.set_status(StatusMessage::error(message), cx);
                    });
                }
            }
            result
        })
    }

    /// Deletes a profile and its secret, and reports the outcome.
    pub fn delete(&mut self, id: Uuid, cx: &mut Context<Self>) -> Task<CoreResult<()>> {
        let service = AppServices::global(cx).profile_service();
        let task = runtime::spawn_blocking_io(cx, move || service.delete(id));

        cx.spawn(async move |this, cx| {
            let result = task.await;
            match &result {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.selected == Some(id) {
                            this.selected = None;
                        }
                        this.set_status(StatusMessage::success("Connection deleted"), cx);
                        this.reload(cx);
                    });
                }
                Err(err) => {
                    let message = err.to_string();
                    let _ = this.update(cx, |this, cx| {
                        this.set_status(StatusMessage::error(message), cx);
                    });
                }
            }
            result
        })
    }

    /// Selects a profile (or clears the selection).
    pub fn select(&mut self, id: Option<Uuid>, cx: &mut Context<Self>) {
        if self.selected == id {
            return;
        }
        self.selected = id;
        if let Some(id) = id {
            cx.emit(ProfilesEvent::Selected(id));
        }
        cx.emit(ProfilesEvent::Changed);
        cx.notify();
    }

    /// Records and publishes an operation result.
    pub fn set_status(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.status_seq = self.status_seq.wrapping_add(1);
        self.last_status = Some(message.clone());
        cx.emit(ProfilesEvent::StatusUpdated(message));
        cx.notify();
    }

    /// Clears the current status message, if any.
    pub fn clear_status(&mut self, cx: &mut Context<Self>) {
        if self.last_status.take().is_some() {
            cx.notify();
        }
    }

    /// Clears the current status message only when it reports a failure.
    ///
    /// A stale "Connection failed" message should disappear as soon as a later operation
    /// succeeds, while a successful notice is left for its own auto-clear timer.
    pub fn clear_error_status(&mut self, cx: &mut Context<Self>) {
        if self
            .last_status
            .as_ref()
            .is_some_and(|status| status.is_error)
        {
            self.last_status = None;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::AppContext as _;

    use super::{ProfilesModel, StatusMessage};

    #[gpui_kit::test]
    fn clear_error_status_only_removes_failures(cx: &mut gpui_kit::TestAppContext) {
        let model = cx.new(|_| ProfilesModel::new(Vec::new(), None));

        model.update(cx, |model, cx| {
            model.set_status(StatusMessage::success("Connection saved"), cx);
        });
        model.update(cx, |model, cx| model.clear_error_status(cx));
        assert_eq!(
            model.read_with(cx, |model, _| model.last_status.clone()),
            Some(StatusMessage::success("Connection saved")),
            "a success message is not an error and must survive"
        );

        model.update(cx, |model, cx| {
            model.set_status(StatusMessage::error("Connection failed"), cx);
        });
        let seq_after_error = model.read_with(cx, |model, _| model.status_seq);
        assert!(
            seq_after_error > 1,
            "every status change bumps the sequence"
        );

        model.update(cx, |model, cx| model.clear_error_status(cx));
        assert_eq!(
            model.read_with(cx, |model, _| model.last_status.clone()),
            None,
            "an error message is cleared"
        );

        model.update(cx, |model, cx| model.clear_status(cx));
        assert_eq!(
            model.read_with(cx, |model, _| model.last_status.clone()),
            None
        );
    }

    #[gpui_kit::test]
    fn clear_status_removes_success_messages(cx: &mut gpui_kit::TestAppContext) {
        let model = cx.new(|_| ProfilesModel::new(Vec::new(), None));
        model.update(cx, |model, cx| {
            model.set_status(StatusMessage::success("Saved"), cx);
        });

        model.update(cx, |model, cx| model.clear_status(cx));
        assert_eq!(
            model.read_with(cx, |model, _| model.last_status.clone()),
            None
        );
    }
}
