mod call_reminder;
mod theme;
mod update;
mod view;

use std::{
    collections::{HashMap, HashSet},
    ops::RangeInclusive,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::component::{
    IndexPath, WindowExt,
    button::{Button, ButtonVariant, ButtonVariants},
    dialog::{DialogAction, DialogClose, DialogFooter},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    select::{SearchableVec, SelectEvent, SelectItem, SelectState},
    slider::{SliderEvent, SliderState, SliderValue},
};
use gpui_kit::{
    App, AppContext, Context, Entity, FocusHandle, IntoElement, ParentElement, SharedString,
    Styled, Subscription, Window, actions, div,
};
use uuid::Uuid;

use crate::{
    agent_options::{self, AgentOptions, DEFAULT},
    audio::{self, Capture, Playback},
    library::{
        Library, LoadedMeetings, Marker, Meeting, MeetingEntry, Provider, Settings,
        TranscriptionMode,
    },
    processing,
};

actions!(
    reuniones,
    [
        AddMarker,
        MoveMeetingUp,
        MoveMeetingDown,
        FindTranscript,
        NextTranscriptMatch,
        PreviousTranscriptMatch
    ]
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Transcript,
    Summary,
    Markers,
}

impl Tab {
    const ALL: [Self; 3] = [Self::Transcript, Self::Summary, Self::Markers];

    fn label(self) -> &'static str {
        match self {
            Self::Summary => "Resumen",
            Self::Transcript => "Transcripción",
            Self::Markers => "Marcadores",
        }
    }
}

#[derive(Clone, Copy)]
enum PlaybackCommand {
    Toggle,
    Jump(u64),
    Seek(u64),
}

const PLAYBACK_SPEEDS: [(f32, &str); 4] = [(1., "1×"), (1.25, "1,25×"), (1.5, "1,5×"), (2., "2×")];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Saving,
    RebuildingAudio,
    Transcribing,
    Summarizing,
    GeneratingMarkers,
}

impl Work {
    fn label(self) -> &'static str {
        match self {
            Self::Saving => "Guardando audio…",
            Self::RebuildingAudio => "Recreando audio…",
            Self::Transcribing => "Transcribiendo con Whisper…",
            Self::Summarizing => "Generando resumen…",
            Self::GeneratingMarkers => "Generando marcadores…",
        }
    }
}

#[derive(Clone, Copy)]
enum Edit {
    Meeting(Uuid),
    Marker(Uuid, Uuid),
}

#[derive(Clone, Copy)]
enum PromptKind {
    Summary,
    Markers,
}

#[derive(Clone)]
struct AgentChoice(String);

impl SelectItem for AgentChoice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.0.clone().into()
    }

    fn value(&self) -> &String {
        &self.0
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div().w_full().cursor_pointer().child(self.title())
    }

    fn render_highlighted(
        &self,
        query: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        div()
            .w_full()
            .cursor_pointer()
            .child(self.0.render_highlighted(query, window, cx))
    }
}

pub(crate) struct Workspace {
    library: Library,
    settings: Settings,
    meetings: Vec<MeetingEntry>,
    search_task: Option<gpui_kit::Task<()>>,
    selected: Option<Uuid>,
    tab: Tab,
    preferences: bool,
    provider_installed: bool,
    codex_signed_in: Option<bool>,
    claude_signed_in: Option<bool>,
    model_select: Option<Entity<SelectState<SearchableVec<AgentChoice>>>>,
    effort_select: Option<Entity<SelectState<Vec<AgentChoice>>>>,
    agent_subscriptions: Vec<Subscription>,
    options_loading: bool,
    options_revision: u64,
    search: Entity<InputState>,
    sidebar_indices: Vec<usize>,
    transcript_search: Entity<InputState>,
    transcript_search_open: bool,
    transcript_matches: Vec<view::TranscriptMatch>,
    transcript_match_index: usize,
    focus: FocusHandle,
    capture: Option<(Meeting, Capture)>,
    call_reminder: call_reminder::CallReminder,
    call_notifications: Option<call_reminder::Notifications>,
    pending_save: Option<(Uuid, audio::FinishedCapture)>,
    starting: bool,
    playback: Option<(Uuid, Playback)>,
    playback_open_failures: HashSet<Uuid>,
    playback_volume: Entity<SliderState>,
    playback_speed: usize,
    available_update: Option<update::AvailableUpdate>,
    ticking: bool,
    timeline: Entity<SliderState>,
    scrubbing: bool,
    jobs: HashMap<Uuid, Work>,
    errors: HashMap<Uuid, String>,
    notice: Option<String>,
    downloading: bool,
    transcript_block_controls: bool,
    transcript_viewports: Entity<HashMap<Uuid, view::TranscriptViewport>>,
    _subscriptions: [Subscription; 5],
}

impl Workspace {
    pub(crate) fn new(
        library: Library,
        settings: Settings,
        loaded: LoadedMeetings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        theme::apply(settings.dark, window, cx);
        let LoadedMeetings {
            mut meetings,
            errors,
        } = loaded;
        let ranks: HashMap<_, _> = settings
            .meeting_order
            .iter()
            .enumerate()
            .map(|(index, id)| (*id, index + 1))
            .collect();
        meetings.sort_by_key(|meeting| ranks.get(&meeting.id).copied().unwrap_or(0));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Buscar reuniones"));
        let search_subscription = cx.subscribe_in(&search, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.refresh_meeting_search(cx);
                cx.notify();
            }
        });
        let timeline = cx.new(|_| SliderState::new().max(1000.).step(1.));
        let playback_volume = cx.new(|_| SliderState::new().max(100.).default_value(100.));
        let volume_subscription = cx.subscribe(&playback_volume, |this, _, event, cx| {
            if let SliderEvent::Change(SliderValue::Single(percent)) = event {
                if let Some((_, playback)) = &this.playback {
                    playback.set_volume(percent / 100.);
                }
                cx.notify();
            }
        });
        let transcript_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Buscar en la transcripción"));
        let transcript_search_subscription = cx.subscribe_in(
            &transcript_search,
            window,
            |this, _, event, _, cx| match event {
                InputEvent::Change => this.refresh_transcript_search(cx),
                InputEvent::PressEnter { shift, .. } => this.move_transcript_match(*shift, cx),
                _ => {}
            },
        );
        let timeline_subscription = cx.subscribe_in(
            &timeline,
            window,
            |this, _, event, window, cx| match event {
                SliderEvent::Change(_) => {
                    this.scrubbing = true;
                    cx.notify();
                }
                SliderEvent::Release(SliderValue::Single(value)) => {
                    this.scrubbing = false;
                    if let Some(meeting) = this.selected_meeting() {
                        let target =
                            (f64::from(*value) * meeting.duration_ms as f64 / 1000.).round() as u64;
                        this.play(meeting.id, PlaybackCommand::Seek(target), window, cx);
                    }
                }
                SliderEvent::Release(_) => this.scrubbing = false,
            },
        );
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |this, cx| {
                if this.capture.is_some() || this.starting {
                    this.notice = Some("Detén la grabación antes de cerrar la ventana.".into());
                } else if this.jobs.values().any(|work| *work == Work::Saving) {
                    this.notice = Some("Espera a que se guarde el audio.".into());
                } else {
                    return true;
                }
                cx.notify();
                false
            })
            .unwrap_or(true)
        });
        let call_notifications =
            call_reminder::Notifications::new(cx).map(|(notifications, responses)| {
                cx.spawn_in(window, async move |weak, cx| {
                    while let Ok((id, action)) = responses.recv().await {
                        let result = weak.update_in(cx, |this, window, cx| {
                            if this.call_reminder.visible == Some(id) {
                                match action {
                                    call_reminder::NotificationAction::Stop => {
                                        this.answer_call_reminder(true, window, cx)
                                    }
                                    call_reminder::NotificationAction::KeepRecording => {
                                        this.answer_call_reminder(false, window, cx)
                                    }
                                    call_reminder::NotificationAction::Open => {
                                        window.activate_window()
                                    }
                                }
                            }
                        });
                        if result.is_err() {
                            break;
                        }
                    }
                })
                .detach();
                notifications
            });
        let quit_subscription = cx.on_app_quit(|this, _| {
            // GPUI waits only 200 ms for quit futures. Complete the writer and
            // metadata synchronously before returning the shutdown future.
            if let Err(error) = this.stop_capture() {
                eprintln!("No se pudo detener la grabación al salir: {error:#}");
            }
            if let Some((_, Err(error))) = this.complete_save() {
                eprintln!("No se pudo guardar la grabación al salir: {error:#}");
            }
            async {}
        });
        let update_check = cx.background_spawn(async { update::check() });
        cx.spawn(async move |weak, cx| {
            if let Some(update) = update_check.await {
                let _ = weak.update(cx, |this, cx| {
                    this.available_update = Some(update);
                    cx.notify();
                });
            }
        })
        .detach();
        Self {
            library,
            settings,
            sidebar_indices: (0..meetings.len()).collect(),
            search_task: None,
            meetings,
            selected: None,
            tab: Tab::Transcript,
            preferences: false,
            provider_installed: false,
            codex_signed_in: None,
            claude_signed_in: None,
            model_select: None,
            effort_select: None,
            agent_subscriptions: Vec::new(),
            options_loading: false,
            options_revision: 0,
            search,
            transcript_search,
            transcript_search_open: false,
            transcript_matches: Vec::new(),
            transcript_match_index: 0,
            focus,
            capture: None,
            call_reminder: call_reminder::CallReminder::default(),
            call_notifications,
            pending_save: None,
            starting: false,
            playback: None,
            playback_open_failures: HashSet::new(),
            playback_volume,
            playback_speed: 0,
            available_update: None,
            ticking: false,
            timeline,
            scrubbing: false,
            jobs: HashMap::new(),
            errors: HashMap::new(),
            notice: (!errors.is_empty()).then(|| errors.join("\n")),
            downloading: false,
            transcript_block_controls: true,
            transcript_viewports: cx.new(|_| HashMap::new()),
            _subscriptions: [
                search_subscription,
                timeline_subscription,
                volume_subscription,
                quit_subscription,
                transcript_search_subscription,
            ],
        }
    }

    fn find_transcript(&mut self, _: &FindTranscript, window: &mut Window, cx: &mut Context<Self>) {
        if self.preferences
            || self.tab != Tab::Transcript
            || !self.selected_meeting().is_some_and(|meeting| {
                meeting
                    .transcript
                    .as_ref()
                    .is_some_and(|segments| !segments.is_empty())
            })
        {
            cx.propagate();
            return;
        }
        self.transcript_search_open = true;
        self.transcript_search.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self.refresh_transcript_search(cx);
    }

    fn close_transcript_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.transcript_search_open {
            self.transcript_search_open = false;
            self.transcript_matches.clear();
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    fn refresh_transcript_search(&mut self, cx: &mut Context<Self>) {
        self.transcript_matches = self
            .selected_meeting()
            .and_then(|meeting| meeting.transcript.as_deref())
            .map(|segments| {
                view::transcript_matches(segments, self.transcript_search.read(cx).value().as_ref())
            })
            .unwrap_or_default();
        self.transcript_match_index = 0;
        self.reveal_transcript_match(cx);
        cx.notify();
    }

    fn move_transcript_match(&mut self, previous: bool, cx: &mut Context<Self>) {
        if self.preferences || self.tab != Tab::Transcript {
            cx.propagate();
            return;
        }
        if !self.transcript_search_open || self.transcript_matches.is_empty() {
            return;
        }
        let count = self.transcript_matches.len();
        self.transcript_match_index = if previous {
            (self.transcript_match_index + count - 1) % count
        } else {
            (self.transcript_match_index + 1) % count
        };
        self.reveal_transcript_match(cx);
        cx.notify();
    }

    fn reveal_transcript_match(&self, cx: &Context<Self>) {
        if let Some(found) = self.transcript_matches.get(self.transcript_match_index)
            && let Some(viewport) = self
                .selected
                .and_then(|id| self.transcript_viewports.read(cx).get(&id))
        {
            viewport.reveal(found.paragraph);
        }
    }

    fn report(&mut self, error: anyhow::Error) {
        self.notice = Some(format!("{error:#}"));
    }

    fn selected_meeting(&self) -> Option<&Meeting> {
        self.meetings
            .iter()
            .find(|entry| Some(entry.id) == self.selected)?
            .loaded
            .as_ref()
    }

    fn refresh_meeting_search(&mut self, cx: &mut Context<Self>) {
        self.search_task = None;
        let query = self.search.read(cx).value().trim().to_lowercase();
        if query.is_empty() {
            for entry in &mut self.meetings {
                if entry.search_text.get().is_some()
                    || std::sync::Arc::strong_count(&entry.search_text) > 1
                {
                    entry.search_text = Default::default();
                }
            }
            self.sidebar_indices = (0..self.meetings.len()).collect();
            return;
        }
        let entries: Vec<_> = self
            .meetings
            .iter()
            .map(|entry| {
                (
                    entry.id,
                    entry.title.to_lowercase(),
                    entry.search_text.clone(),
                )
            })
            .collect();
        let library = self.library.clone();
        let executor = cx.background_executor().clone();
        // Replacing the task cancels the previous query before it can publish stale indices.
        self.sidebar_indices.clear();
        self.search_task = Some(cx.spawn(async move |weak, cx| {
            executor.timer(Duration::from_millis(120)).await;
            let indices = executor
                .spawn(async move {
                    let mut matches = Vec::new();
                    for (index, (id, title, cache)) in entries.into_iter().enumerate() {
                        if title.contains(&query) {
                            matches.push(index);
                            continue;
                        }
                        if cache.get().is_none()
                            && let Ok(text) = library.search_text(id)
                        {
                            let _ = cache.set(text);
                        }
                        if cache.get().is_some_and(|text| text.contains(&query)) {
                            matches.push(index);
                        }
                    }
                    matches
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.search_task = None;
                this.sidebar_indices = indices;
                cx.notify();
            });
        }));
    }

    fn reorder_meeting(&mut self, dragged: Uuid, target: Uuid, cx: &mut Context<Self>) {
        if !self.search.read(cx).value().trim().is_empty() {
            return;
        }
        let Some(source) = self
            .meetings
            .iter()
            .position(|meeting| meeting.id == dragged)
        else {
            return;
        };
        let Some(destination) = self
            .meetings
            .iter()
            .position(|meeting| meeting.id == target)
        else {
            return;
        };
        if source == destination {
            return;
        }
        let mut order: Vec<_> = self.meetings.iter().map(|meeting| meeting.id).collect();
        let id = order.remove(source);
        order.insert(destination, id);
        let previous = std::mem::replace(&mut self.settings.meeting_order, order);
        if let Err(error) = self.library.save_settings(&self.settings) {
            self.settings.meeting_order = previous;
            self.report(error);
        } else {
            let meeting = self.meetings.remove(source);
            self.meetings.insert(destination, meeting);
        }
        cx.notify();
    }

    fn move_meeting(&mut self, id: Uuid, offset: isize, cx: &mut Context<Self>) {
        let target = self
            .meetings
            .iter()
            .position(|meeting| meeting.id == id)
            .and_then(|index| index.checked_add_signed(offset))
            .and_then(|index| self.meetings.get(index))
            .map(|meeting| meeting.id);
        if let Some(target) = target {
            self.reorder_meeting(id, target, cx);
        }
    }

    fn select(&mut self, id: Option<Uuid>, window: &mut Window, cx: &mut Context<Self>) {
        self.preferences = false;
        if self.selected == id {
            return;
        }
        if let Some(entry) = self.meetings.iter_mut().find(|entry| Some(entry.id) == id)
            && let Err(error) = entry.load(&self.library)
        {
            self.report(error);
            return;
        }
        self.close_transcript_search(window, cx);
        self.playback = None;
        self.reset_timeline(window, cx);
        self.selected = id;
        self.release_inactive_meetings();
        self.tab = Tab::Transcript;
        self.notice = None;
    }

    fn release_inactive_meetings(&mut self) {
        for entry in &mut self.meetings {
            if Some(entry.id) != self.selected && !self.jobs.contains_key(&entry.id) {
                entry.loaded = None;
            }
        }
    }

    fn record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.starting || self.capture.is_some() || self.pending_save.is_some() {
            return;
        }
        self.starting = true;
        self.notice = None;
        self.playback = None;
        let permission = cx.background_spawn(async { audio::request_microphone() });
        cx.spawn_in(window, async move |weak, cx| {
            let granted = permission.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.starting = false;
                let result = granted.and_then(|granted| {
                    ensure!(granted, "Permite el acceso al micrófono en Configuración del Sistema → Privacidad y seguridad.");
                    let mut meeting = Meeting::new("Reunión de Teams".into());
                    meeting.recording_warning = Some("La grabación se interrumpió antes de finalizar.".into());
                    let directory = this.library.meeting_dir(meeting.id);
                    std::fs::create_dir_all(&directory)?;
                    let result = Capture::start(directory, this.settings.noise_reduction).and_then(|capture| {
                        this.library.save_meeting(&meeting)?;
                        Ok(capture)
                    });
                    match result {
                        Ok(capture) => {
                            this.preferences = false;
                            let id = meeting.id;
                            this.capture = Some((meeting, capture));
                            if this.settings.detect_teams_call_end
                                && let Some(notifications) = &this.call_notifications
                            {
                                notifications.request_permission();
                            }
                            this.monitor_teams_call(id, window, cx);
                            this.reset_timeline(window, cx);
                            this.ensure_ticker(window, cx);
                            Ok(())
                        }
                        Err(error) => {
                            let _ = this.library.delete_meeting(meeting.id);
                            Err(error)
                        }
                    }
                });
                if let Err(error) = result { this.report(error); }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn add_marker(&mut self, _: &AddMarker, _: &mut Window, cx: &mut Context<Self>) {
        if let Some((meeting, capture)) = self.capture.as_mut() {
            if capture.is_paused() {
                return;
            }
            let position = capture.elapsed_ms();
            let marker = Marker {
                id: Uuid::new_v4(),
                ms: position,
                label: "Momento importante".into(),
                generated: false,
            };
            meeting.markers.push(marker);
            if let Err(error) = self.library.save_meeting(meeting) {
                self.report(error);
            }
        } else if let Some(meeting) = self.selected_meeting() {
            let id = meeting.id;
            if self.starting
                || meeting.duration_ms == 0
                || self.jobs.get(&id) == Some(&Work::Saving)
            {
                return;
            }
            let position = self
                .playback
                .as_ref()
                .filter(|(active, _)| *active == id)
                .map_or(0, |(_, playback)| playback.position_ms(meeting.duration_ms));
            let result = self.update_meeting(id, |meeting| {
                meeting.markers.push(Marker {
                    id: Uuid::new_v4(),
                    ms: position,
                    label: "Momento importante".into(),
                    generated: false,
                });
                meeting.markers.sort_by_key(|marker| marker.ms);
            });
            if let Err(error) = result {
                self.report(error);
            }
        }
        cx.notify();
    }

    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.stop_capture() {
            Ok(Some(id)) => {
                self.refresh_meeting_search(cx);
                self.select(Some(id), window, cx);
                self.ensure_ticker(window, cx);
            }
            Ok(None) => return,
            Err(error) => self.report(error),
        }
        cx.notify();
    }

    fn stop_capture(&mut self) -> Result<Option<Uuid>> {
        let Some((mut meeting, capture)) = self.capture.take() else {
            return Ok(None);
        };
        self.clear_call_reminder();
        self.call_reminder = call_reminder::CallReminder::default();
        let id = meeting.id;
        let finished = capture.finish()?;
        meeting.duration_ms = finished.duration_ms;
        self.meetings.insert(0, MeetingEntry::from_meeting(meeting));
        self.jobs.insert(id, Work::Saving);
        self.pending_save = Some((id, finished));
        Ok(Some(id))
    }

    fn clear_call_reminder(&mut self) {
        if let Some(id) = self.call_reminder.visible.take()
            && let Some(notifications) = &self.call_notifications
        {
            notifications.dismiss(id);
        }
    }

    fn answer_call_reminder(&mut self, stop: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.call_reminder.visible.is_none() {
            return;
        }
        self.clear_call_reminder();
        if stop {
            self.finish(window, cx);
        }
        cx.notify();
    }

    fn monitor_teams_call(&self, recording: Uuid, window: &Window, cx: &mut Context<Self>) {
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                let enabled = weak
                    .update_in(cx, |this, _, _| {
                        this.capture
                            .as_ref()
                            .filter(|(meeting, _)| meeting.id == recording)
                            .map(|_| this.settings.detect_teams_call_end)
                    })
                    .ok()
                    .flatten();
                match enabled {
                    None => break,
                    Some(false) => {}
                    Some(true) => {
                        let input = executor.spawn(async { audio::teams_input_active() }).await;
                        let _ = weak.update_in(cx, |this, _, cx| {
                            if !this.settings.detect_teams_call_end
                                || !this
                                    .capture
                                    .as_ref()
                                    .is_some_and(|(meeting, _)| meeting.id == recording)
                            {
                                return;
                            }
                            if input == Some(true) && this.call_reminder.visible.is_some() {
                                this.clear_call_reminder();
                                cx.notify();
                            }
                            if this.call_reminder.observe(input, Instant::now()) {
                                let id = Uuid::new_v4();
                                this.call_reminder.visible = Some(id);
                                if let Some(notifications) = &this.call_notifications {
                                    notifications.show(id);
                                }
                                cx.notify();
                            }
                        });
                    }
                }
                executor.timer(Duration::from_secs(1)).await;
            }
        })
        .detach();
    }

    fn complete_save(&mut self) -> Option<(Uuid, Result<()>)> {
        let (id, finished) = self.pending_save.take()?;
        let audio_result = finished
            .writer
            .join()
            .map_err(|_| anyhow::anyhow!("El proceso de escritura de audio se interrumpió"))
            .and_then(|result| result)
            .context("La grabación quedó incompleta al guardar el audio");
        let warning = match &audio_result {
            Ok(()) => finished.warning,
            Err(error) => Some(format!("{error:#}")),
        };
        let metadata_result =
            self.update_meeting(id, |meeting| meeting.recording_warning = warning);
        self.jobs.remove(&id);
        Some((id, audio_result.and(metadata_result)))
    }

    fn download(&mut self, cx: &mut Context<Self>) {
        if self.downloading
            || self
                .library
                .transcription_ready(self.settings.vad_enabled())
        {
            return;
        }
        self.downloading = true;
        self.notice = None;
        let path = self.library.model_path();
        let selected = self.selected.filter(|id| {
            self.selected_meeting()
                .is_some_and(|meeting| meeting.id == *id && meeting.transcript.is_none())
        });
        let use_vad = self.settings.vad_enabled();
        let task = cx.background_spawn(async move { processing::download_model(&path, use_vad) });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.downloading = false;
                match result {
                    Ok(()) => {
                        if let Some(id) = selected {
                            this.start_transcript(id, cx);
                        }
                    }
                    Err(error) => this.report(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn request_transcript(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.jobs.contains_key(&id) {
            return;
        }
        let Some(meeting) = self.selected_meeting().filter(|meeting| meeting.id == id) else {
            return;
        };
        let mut description = String::from(
            "Whisper volverá a procesar el audio guardado. Si termina correctamente, se perderán las correcciones de la transcripción y podrán reaparecer los bloques eliminados. Los marcadores manuales se conservan.",
        );
        if meeting.summary.is_some() {
            description.push_str(" El resumen actual, incluidas tus ediciones, se retirará porque sus referencias pueden cambiar.");
        }
        if (self.settings.automatic || self.settings.automatic_markers)
            && let Some(provider) = self.settings.provider
        {
            description.push_str(&format!(
                " La generación automática enviará la nueva transcripción a {}.",
                provider.name()
            ));
        }
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog
                .confirm()
                .title("¿Volver a generar la transcripción?")
                .description(description.clone())
                .ok_text("Volver a generar")
                .cancel_text("Cancelar")
                .footer(view::confirmation_footer(
                    "Volver a generar",
                    ButtonVariant::Primary,
                ))
                .on_ok(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.start_transcript(id, cx));
                    true
                })
        });
    }

    fn start_transcript(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.jobs.contains_key(&id) {
            return;
        }
        let directory = self.library.meeting_dir(id);
        let model = self.library.model_path();
        if !self
            .library
            .transcription_ready(self.settings.vad_enabled())
        {
            return;
        }
        for (file, source) in [
            (audio::MIC_FILE, "del micrófono"),
            (audio::TEAMS_FILE, "de Teams"),
        ] {
            if !directory.join(file).is_file() {
                self.errors.insert(
                    id,
                    format!("No se encontró el audio {source} para transcribir esta reunión."),
                );
                cx.notify();
                return;
            }
        }
        self.jobs.insert(id, Work::Transcribing);
        self.errors.remove(&id);
        let mode = self.settings.transcription_mode;
        let use_vad = self.settings.vad_enabled();
        let task = cx.background_spawn(async move {
            processing::transcribe(&directory, &model, mode, use_vad)
        });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.jobs.remove(&id);
                let result = result.and_then(|segments| {
                    this.update_meeting(id, |meeting| {
                        if meeting.transcript.is_some() {
                            meeting.summary = None;
                            meeting.summary_stale = false;
                            meeting.markers_stale =
                                meeting.markers.iter().any(|marker| marker.generated);
                        }
                        meeting.transcript = Some(segments.into());
                    })
                });
                match result {
                    Ok(()) => {
                        this.refresh_meeting_search(cx);
                        this.transcript_viewports.update(cx, |viewports, _| {
                            viewports.remove(&id);
                        });
                        if this.selected == Some(id) && this.transcript_search_open {
                            this.refresh_transcript_search(cx);
                        }
                        if let Some(provider) = this.settings.provider {
                            if this.settings.automatic {
                                this.start_summary(
                                    id,
                                    provider,
                                    this.settings.automatic_markers,
                                    cx,
                                );
                            } else if this.settings.automatic_markers {
                                this.start_markers(id, provider, cx);
                            }
                        }
                    }
                    Err(error) => {
                        this.errors.insert(id, format!("{error:#}"));
                    }
                }
                this.release_inactive_meetings();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn request_summary(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.settings.provider else {
            self.preferences = true;
            cx.notify();
            return;
        };
        let regenerating = self
            .selected_meeting()
            .is_some_and(|meeting| meeting.id == id && meeting.summary.is_some());
        if self.settings.automatic && !regenerating {
            self.start_summary(id, provider, false, cx);
            return;
        }
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog
                .confirm()
                .title(if regenerating { "¿Volver a generar el resumen?" } else { "¿Generar resumen?" })
                .description(if regenerating {
                    format!("Se enviará la transcripción a {} y se reemplazará el resumen actual, incluidas tus ediciones.", provider.name())
                } else {
                    format!("Se enviará la transcripción a {}. El audio se queda en tu Mac.", provider.name())
                })
                .ok_text(if regenerating { "Volver a generar" } else { "Generar resumen" })
                .footer(view::confirmation_footer(
                    if regenerating { "Volver a generar" } else { "Generar resumen" },
                    ButtonVariant::Primary,
                ))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.start_summary(id, provider, false, cx));
                    true
                })
        });
    }

    fn start_summary(
        &mut self,
        id: Uuid,
        provider: Provider,
        generate_markers_afterwards: bool,
        cx: &mut Context<Self>,
    ) {
        if self.jobs.contains_key(&id) {
            return;
        }
        let Some(segments) = self
            .meetings
            .iter()
            .find(|meeting| meeting.id == id)
            .and_then(|entry| entry.loaded.as_ref())
            .and_then(|meeting| meeting.transcript.as_ref())
            .filter(|segments| !segments.is_empty())
            .cloned()
        else {
            return;
        };
        self.jobs.insert(id, Work::Summarizing);
        self.errors.remove(&id);
        let preferences = self.settings.agent(provider).clone();
        let prompt = self.settings.summary_prompt.clone();
        let task = cx.background_spawn(async move {
            processing::summarize(provider, &preferences, &segments, prompt.as_deref())
        });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.jobs.remove(&id);
                let result = result.and_then(|summary| {
                    this.update_meeting(id, |meeting| {
                        meeting.summary = Some(summary);
                        meeting.summary_stale = false;
                    })
                });
                if generate_markers_afterwards
                    && this.settings.automatic_markers
                    && this.settings.provider == Some(provider)
                {
                    this.start_markers(id, provider, cx);
                }
                if let Err(error) = result {
                    this.errors.insert(id, format!("{error:#}"));
                }
                this.release_inactive_meetings();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn request_markers(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.settings.provider else {
            self.toggle_preferences(window, cx);
            return;
        };
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog.confirm()
                .title("¿Generar marcadores?")
                .description(format!("Se enviará el texto con sus tiempos a {}. El audio y los nombres de hablantes no se envían. Se reemplazarán los marcadores generados anteriormente y se conservarán los manuales y los que hayas renombrado.", provider.name()))
                .ok_text("Generar marcadores")
                .footer(view::confirmation_footer("Generar marcadores", ButtonVariant::Primary))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.start_markers(id, provider, cx));
                    true
                })
        });
    }

    fn start_markers(&mut self, id: Uuid, provider: Provider, cx: &mut Context<Self>) {
        if self.jobs.contains_key(&id) {
            return;
        }
        let Some(segments) = self
            .meetings
            .iter()
            .find(|meeting| meeting.id == id)
            .and_then(|entry| entry.loaded.as_ref())
            .and_then(|meeting| meeting.transcript.as_ref())
            .filter(|segments| !segments.is_empty())
            .cloned()
        else {
            return;
        };
        self.jobs.insert(id, Work::GeneratingMarkers);
        self.errors.remove(&id);
        let preferences = self.settings.agent(provider).clone();
        let prompt = self.settings.markers_prompt.clone();
        let task = cx.background_spawn(async move {
            processing::generate_markers(provider, &preferences, &segments, prompt.as_deref())
        });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.jobs.remove(&id);
                let result = result.and_then(|markers| {
                    this.update_meeting(id, |meeting| meeting.replace_generated_markers(markers))
                });
                if let Err(error) = result {
                    this.errors.insert(id, format!("{error:#}"));
                }
                this.release_inactive_meetings();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn update_meeting(&mut self, id: Uuid, update: impl FnOnce(&mut Meeting)) -> Result<()> {
        let meeting = self
            .meetings
            .iter_mut()
            .find(|meeting| meeting.id == id)
            .context("No se encontró la reunión")?;
        let mut updated = meeting.load(&self.library)?.clone();
        update(&mut updated);
        self.library.save_meeting(&updated)?;
        *meeting = MeetingEntry::from_meeting(updated);
        Ok(())
    }

    fn update_settings(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Settings),
    ) -> bool {
        let mut settings = self.settings.clone();
        update(&mut settings);
        self.notice = None;
        cx.notify();
        match self.library.save_settings(&settings) {
            Ok(()) => {
                self.settings = settings;
                true
            }
            Err(error) => {
                self.report(error);
                false
            }
        }
    }

    fn open_recordings_folder(&mut self, cx: &mut Context<Self>) {
        let directory = self.library.meetings_dir();
        let task = cx.background_spawn(async move {
            let status = std::process::Command::new("/usr/bin/open")
                .arg(directory)
                .status()
                .context("No se pudo abrir la carpeta en Finder")?;
            ensure!(
                status.success(),
                "Finder no pudo abrir la carpeta de grabaciones"
            );
            Ok::<_, anyhow::Error>(())
        });
        cx.spawn(async move |weak, cx| {
            if let Err(error) = task.await {
                let _ = weak.update(cx, |this, cx| {
                    this.report(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn toggle_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preferences = !self.preferences;
        self.notice = None;
        if self.preferences {
            self.check_provider(cx);
            self.refresh_agent_options(window, cx);
        }
        cx.notify();
    }

    fn check_provider(&mut self, cx: &mut Context<Self>) {
        let executable = self.settings.provider.and_then(Provider::executable);
        self.provider_installed = executable.is_some();
        let Some(provider @ (Provider::Codex | Provider::Claude)) = self.settings.provider else {
            return;
        };
        let Some(path) = executable else {
            return;
        };
        let task = cx.background_spawn(async move {
            match provider {
                Provider::Codex => processing::codex_signed_in(&path),
                Provider::Claude => processing::claude_signed_in(&path),
                Provider::Copilot => return None,
            }
            .ok()
        });
        cx.spawn(async move |weak, cx| {
            let status = task.await;
            let _ = weak.update(cx, |this, cx| {
                match provider {
                    Provider::Codex => this.codex_signed_in = status,
                    Provider::Claude => this.claude_signed_in = status,
                    Provider::Copilot => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_provider(&mut self, provider: Provider, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.provider != Some(provider)
            && self.update_settings(cx, |settings| {
                settings.provider = Some(provider);
                settings.automatic = false;
                settings.automatic_markers = false;
            })
        {
            self.check_provider(cx);
            self.refresh_agent_options(window, cx);
        }
    }

    fn refresh_agent_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.settings.provider else {
            return;
        };
        self.options_revision += 1;
        let revision = self.options_revision;
        self.install_agent_selects(
            provider,
            AgentOptions {
                models: Vec::new(),
                efforts: Vec::new(),
            },
            window,
            cx,
        );
        self.options_loading = true;
        let preferences = self.settings.agent(provider).clone();
        let task =
            cx.background_spawn(async move { agent_options::discover(provider, &preferences) });
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.options_revision != revision {
                    return;
                }
                this.options_loading = false;
                match result {
                    Ok(options) => this.install_agent_selects(provider, options, window, cx),
                    Err(error) => this.report(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn install_agent_selects(
        &mut self,
        provider: Provider,
        mut options: AgentOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preferences = self.settings.agent(provider);
        let selected_model = preferences.model.clone().unwrap_or_else(|| DEFAULT.into());
        let selected_effort = preferences.effort.clone().unwrap_or_else(|| DEFAULT.into());
        options.models.retain(|model| model != DEFAULT);
        options.efforts.retain(|effort| effort != DEFAULT);
        options.models.insert(0, DEFAULT.into());
        options.efforts.insert(0, DEFAULT.into());
        // Preserve saved choices while the catalog is loading or temporarily unavailable.
        if !options.models.contains(&selected_model) {
            options.models.push(selected_model.clone());
        }
        if !options.efforts.contains(&selected_effort) {
            options.efforts.push(selected_effort.clone());
        }
        let model_index = options
            .models
            .iter()
            .position(|model| *model == selected_model)
            .unwrap_or_default();
        let effort_index = options
            .efforts
            .iter()
            .position(|effort| *effort == selected_effort)
            .unwrap_or_default();
        let model_items = SearchableVec::new(
            options
                .models
                .into_iter()
                .map(AgentChoice)
                .collect::<Vec<_>>(),
        );
        let model = if let Some(model) = &self.model_select {
            model.update(cx, |state, cx| {
                state.set_items(model_items, window, cx);
                state.set_selected_index(Some(IndexPath::new(model_index)), window, cx);
            });
            model.clone()
        } else {
            cx.new(|cx| {
                SelectState::new(model_items, Some(IndexPath::new(model_index)), window, cx)
                    .searchable(true)
            })
        };
        let effort_items = options
            .efforts
            .into_iter()
            .map(AgentChoice)
            .collect::<Vec<_>>();
        let effort = if let Some(effort) = &self.effort_select {
            effort.update(cx, |state, cx| {
                state.set_items(effort_items, window, cx);
                state.set_selected_index(Some(IndexPath::new(effort_index)), window, cx);
            });
            effort.clone()
        } else {
            cx.new(|cx| {
                SelectState::new(effort_items, Some(IndexPath::new(effort_index)), window, cx)
            })
        };
        self.agent_subscriptions = vec![
            cx.subscribe_in(&model, window, move |this, _, event, window, cx| {
                if this.settings.provider != Some(provider) {
                    return;
                }
                if let SelectEvent::Confirm(Some(value)) = event {
                    let value = (value != DEFAULT).then(|| value.clone());
                    let preferences = this.settings.agent(provider);
                    if preferences.model == value {
                        return;
                    }
                    this.update_settings(cx, |settings| {
                        let preferences = settings.agent_mut(provider);
                        preferences.model = value;
                        preferences.effort = None;
                    });
                    this.refresh_agent_options(window, cx);
                }
            }),
            cx.subscribe_in(&effort, window, move |this, _, event, window, cx| {
                if this.settings.provider != Some(provider) {
                    return;
                }
                if let SelectEvent::Confirm(Some(value)) = event
                    && !this.update_settings(cx, |settings| {
                        settings.agent_mut(provider).effort =
                            (value != DEFAULT).then(|| value.clone());
                    })
                {
                    this.refresh_agent_options(window, cx);
                }
            }),
        ];
        self.model_select = Some(model);
        self.effort_select = Some(effort);
    }

    fn set_automatic(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.settings.provider else {
            return;
        };
        if !enabled {
            self.update_settings(cx, |settings| settings.automatic = false);
            return;
        }
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog.confirm()
                .title("¿Generar resúmenes automáticamente?")
                .description(format!("Después de transcribir cada reunión, la app enviará el texto a {}. El audio se queda en tu Mac.", provider.name()))
                .ok_text("Activar")
                .footer(view::confirmation_footer("Activar", ButtonVariant::Primary))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        if this.settings.provider == Some(provider) {
                            return this.update_settings(cx, |settings| settings.automatic = true);
                        }
                        false
                    }).unwrap_or(false)
                })
        });
    }

    fn set_automatic_markers(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(provider) = self.settings.provider else {
            return;
        };
        if !enabled {
            self.update_settings(cx, |settings| settings.automatic_markers = false);
            return;
        }
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog.confirm()
                .title("¿Generar marcadores automáticamente?")
                .description(format!("Al finalizar la grabación y su transcripción, la app enviará el texto con sus tiempos a {} para generar marcadores. El audio se queda en tu Mac.", provider.name()))
                .ok_text("Activar")
                .footer(view::confirmation_footer("Activar", ButtonVariant::Primary))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        if this.settings.provider == Some(provider) {
                            return this.update_settings(cx, |settings| settings.automatic_markers = true);
                        }
                        false
                    }).unwrap_or(false)
                })
        });
    }

    fn set_noise_reduction(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.update_settings(cx, |settings| settings.noise_reduction = enabled);
    }

    fn set_detect_teams_call_end(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !self.update_settings(cx, |settings| settings.detect_teams_call_end = enabled) {
            return;
        }
        if !enabled {
            self.clear_call_reminder();
            self.call_reminder = call_reminder::CallReminder::default();
        } else if self.capture.is_some()
            && let Some(notifications) = &self.call_notifications
        {
            notifications.request_permission();
        }
    }

    fn set_vad_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.update_settings(cx, |settings| settings.vad_enabled = Some(enabled));
    }

    fn set_transcription_mode(&mut self, mode: TranscriptionMode, cx: &mut Context<Self>) {
        if self.settings.transcription_mode == mode {
            return;
        }
        self.update_settings(cx, |settings| settings.transcription_mode = mode);
    }

    fn set_theme(&mut self, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.update_settings(cx, |settings| settings.dark = Some(dark)) {
            theme::apply(Some(dark), window, cx);
        }
    }

    fn edit(&self, target: Edit, initial: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        let weak = cx.weak_entity();
        let title = match target {
            Edit::Meeting(_) => "Renombrar reunión",
            Edit::Marker(..) => "Cambiar nombre del marcador",
        };
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            let name = input.clone();
            dialog
                .confirm()
                .title(title)
                .child(Input::new(&input))
                .ok_text("Guardar")
                .footer(view::confirmation_footer("Guardar", ButtonVariant::Primary))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    let name = name.read(cx).value().trim().to_owned();
                    if name.is_empty() {
                        return false;
                    }
                    weak.update(cx, |this, cx| {
                        let id = match target {
                            Edit::Meeting(id) | Edit::Marker(id, _) => id,
                        };
                        let result = this.update_meeting(id, |meeting| match target {
                            Edit::Meeting(_) => meeting.title = name,
                            Edit::Marker(_, marker_id) => {
                                if let Some(marker) =
                                    meeting.markers.iter_mut().find(|m| m.id == marker_id)
                                {
                                    marker.label = name;
                                    marker.generated = false;
                                }
                            }
                        });
                        let success = result.is_ok();
                        if success && matches!(target, Edit::Meeting(_)) {
                            this.refresh_meeting_search(cx);
                        }
                        if let Err(error) = result {
                            this.report(error);
                        }
                        cx.notify();
                        success
                    })
                    .unwrap_or(false)
                })
        });
    }

    fn edit_prompt(&self, kind: PromptKind, window: &mut Window, cx: &mut Context<Self>) {
        let (title, default, saved) = match kind {
            PromptKind::Summary => (
                "Instrucciones del resumen",
                processing::DEFAULT_SUMMARY_PROMPT,
                self.settings.summary_prompt.as_deref(),
            ),
            PromptKind::Markers => (
                "Instrucciones de los marcadores",
                processing::DEFAULT_MARKERS_PROMPT,
                self.settings.markers_prompt.as_deref(),
            ),
        };
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(8)
                .default_value(saved.unwrap_or(default))
        });
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            let text = input.clone();
            let reset = input.clone();
            dialog.confirm()
                .title(title)
                .description("Personaliza el enfoque y el nivel de detalle. Se aplicará a las próximas generaciones manuales y automáticas.")
                .child(Textarea::new(&input))
                .ok_text("Guardar")
                .cancel_text("Cancelar")
                .footer(DialogFooter::new()
                    .child(Button::new("reset-prompt")
                        .ghost().cursor_pointer().label("Restablecer")
                        .on_click(move |_, window, cx| reset.update(cx, |input, cx| input.set_value(default, window, cx))))
                    .child(div().flex_1())
                    .child(DialogClose::new()
                        .trigger(|button| button.label("Cancelar").cursor_pointer()))
                    .child(DialogAction::new().child(
                        Button::new("save-prompt")
                            .primary().label("Guardar").cursor_pointer())))
                .on_ok(move |_, _, cx| {
                    let value = text.read(cx).value().trim().to_owned();
                    let value = (!value.is_empty() && value != default).then_some(value);
                    weak.update(cx, |this, cx| {
                        let mut settings = this.settings.clone();
                        match kind {
                            PromptKind::Summary => settings.summary_prompt = value,
                            PromptKind::Markers => settings.markers_prompt = value,
                        }
                        match this.library.save_settings(&settings) {
                            Ok(()) => { this.settings = settings; cx.notify(); true }
                            Err(error) => { this.report(error); cx.notify(); false }
                        }
                    }).unwrap_or(false)
                })
        });
    }

    fn edit_summary(&self, id: Uuid, initial: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(6)
                .default_value(initial)
        });
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            let text = input.clone();
            dialog
                .confirm()
                .title("Editar resumen")
                .child(Textarea::new(&input))
                .ok_text("Guardar")
                .footer(view::confirmation_footer("Guardar", ButtonVariant::Primary))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    let text = text.read(cx).value().trim().to_owned();
                    if text.is_empty() {
                        return false;
                    }
                    weak.update(cx, |this, cx| {
                        let result = this.update_meeting(id, |meeting| {
                            if let Some(summary) = meeting.summary.as_mut() {
                                summary.content.summary = text;
                            }
                        });
                        let saved = result.is_ok();
                        if let Err(error) = result {
                            this.report(error);
                        }
                        cx.notify();
                        saved
                    })
                    .unwrap_or(false)
                })
        });
    }

    fn edit_transcript_block(
        &self,
        id: Uuid,
        ids: RangeInclusive<usize>,
        initial: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(6)
                .default_value(&initial)
        });
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            let ids = ids.clone();
            let input = input.clone();
            let initial = initial.clone();
            dialog
                .confirm()
                .title("Editar bloque de la transcripción")
                .child(Textarea::new(&input))
                .ok_text("Guardar")
                .footer(view::confirmation_footer("Guardar", ButtonVariant::Primary))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    let text = input.read(cx).value().trim().to_owned();
                    if text.is_empty() {
                        return false;
                    }
                    if text == initial {
                        return true;
                    }
                    weak.update(cx, |this, cx| {
                        this.update_transcript_block(id, cx, |meeting| {
                            meeting.edit_transcript_block(ids.clone(), text);
                        })
                    })
                    .unwrap_or(false)
                })
        });
    }

    fn delete_transcript_block(
        &self,
        id: Uuid,
        ids: RangeInclusive<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            let ids = ids.clone();
            dialog
                .confirm()
                .title("¿Eliminar este bloque de la transcripción?")
                .description("Se quitará el texto del bloque. El audio se conservará.")
                .ok_text("Eliminar bloque")
                .ok_variant(ButtonVariant::Danger)
                .footer(view::confirmation_footer(
                    "Eliminar bloque",
                    ButtonVariant::Danger,
                ))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        this.update_transcript_block(id, cx, |meeting| {
                            meeting.delete_transcript_block(ids.clone());
                        })
                    })
                    .unwrap_or(false)
                })
        });
    }

    fn update_transcript_block(
        &mut self,
        id: Uuid,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Meeting),
    ) -> bool {
        if self.jobs.contains_key(&id) {
            return false;
        }
        if let Err(error) = self.update_meeting(id, update) {
            self.report(error);
            cx.notify();
            return false;
        }
        self.refresh_meeting_search(cx);
        self.transcript_viewports.update(cx, |viewports, _| {
            if let Some(viewport) = viewports.get_mut(&id) {
                viewport.remeasure();
            }
        });
        if self.selected == Some(id) && self.transcript_search_open {
            self.refresh_transcript_search(cx);
        }
        cx.notify();
        true
    }

    fn delete_marker(
        &self,
        id: Uuid,
        marker_id: Uuid,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog
                .confirm()
                .title(format!("¿Eliminar el marcador «{label}»?"))
                .description("El audio y la transcripción se conservarán.")
                .ok_text("Eliminar")
                .ok_variant(ButtonVariant::Danger)
                .footer(view::confirmation_footer("Eliminar", ButtonVariant::Danger))
                .cancel_text("Cancelar")
                .on_ok(move |_, _, cx| {
                    weak.update(cx, |this, cx| {
                        if this.jobs.get(&id) == Some(&Work::GeneratingMarkers) {
                            return false;
                        }
                        let result = this.update_meeting(id, |meeting| {
                            meeting.markers.retain(|marker| marker.id != marker_id);
                        });
                        let saved = result.is_ok();
                        if let Err(error) = result {
                            this.report(error);
                        }
                        cx.notify();
                        saved
                    })
                    .unwrap_or(false)
                })
        });
    }

    fn delete(&self, id: Uuid, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let weak = weak.clone();
            dialog
                .confirm()
                .title(format!("¿Eliminar «{title}»?"))
                .description("Se eliminarán el audio, la transcripción y todos los marcadores.")
                .ok_text("Eliminar")
                .ok_variant(ButtonVariant::Danger)
                .footer(view::confirmation_footer("Eliminar", ButtonVariant::Danger))
                .cancel_text("Cancelar")
                .on_ok(move |_, window, cx| {
                    weak.update(cx, |this, cx| {
                        if this.jobs.contains_key(&id) {
                            return false;
                        }
                        if let Err(error) = this.library.delete_meeting(id) {
                            this.report(error);
                            cx.notify();
                            return true;
                        }
                        this.playback = None;
                        this.reset_timeline(window, cx);
                        this.close_transcript_search(window, cx);
                        this.meetings.retain(|meeting| meeting.id != id);
                        this.refresh_meeting_search(cx);
                        this.errors.remove(&id);
                        this.playback_open_failures.remove(&id);
                        this.transcript_viewports.update(cx, |viewports, _| {
                            viewports.remove(&id);
                        });
                        this.selected = None;
                        this.select(this.meetings.first().map(|meeting| meeting.id), window, cx);
                        this.tab = Tab::Transcript;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false)
                })
        });
    }

    fn rebuild_playback_audio(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.jobs.contains_key(&id) || !self.playback_open_failures.contains(&id) {
            return;
        }
        let directory = self.library.meeting_dir(id);
        self.jobs.insert(id, Work::RebuildingAudio);
        self.notice = None;
        let task = cx.background_spawn(async move {
            audio::mix_tracks(&directory).context("No se pudo recrear el audio de reproducción")
        });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                this.jobs.remove(&id);
                match result {
                    Ok(()) => {
                        this.playback_open_failures.remove(&id);
                        this.notice = Some("Ya puedes reproducir el audio de la reunión.".into());
                    }
                    Err(error) => this.report(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn play(
        &mut self,
        id: Uuid,
        command: PlaybackCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capture.is_some()
            || self.starting
            || matches!(
                self.jobs.get(&id),
                Some(Work::Saving | Work::RebuildingAudio)
            )
        {
            return;
        }
        let duration = self
            .selected_meeting()
            .filter(|meeting| meeting.id == id)
            .map_or(0, |meeting| meeting.duration_ms);
        if duration == 0 {
            return;
        }

        let result = (|| -> Result<()> {
            if self
                .playback
                .as_ref()
                .is_none_or(|(active, _)| *active != id)
            {
                let directory = self.library.meeting_dir(id);
                let playback = match Playback::open(&directory) {
                    Ok(playback) => playback,
                    Err(error) => {
                        if directory.join(audio::MIC_FILE).is_file()
                            && directory.join(audio::TEAMS_FILE).is_file()
                        {
                            self.playback_open_failures.insert(id);
                        }
                        return Err(error);
                    }
                };
                self.playback_open_failures.remove(&id);
                let percent = self.playback_volume.read(cx).value().start();
                playback.set_volume(percent / 100.);
                playback.set_rate(PLAYBACK_SPEEDS[self.playback_speed].0);
                self.playback = Some((id, playback));
            }
            let (_, playback) = self
                .playback
                .as_ref()
                .context("No se pudo abrir la grabación")?;
            match command {
                PlaybackCommand::Toggle if playback.is_playing() => playback.pause(),
                PlaybackCommand::Toggle => playback.play()?,
                PlaybackCommand::Jump(position) | PlaybackCommand::Seek(position) => {
                    let position = position.min(duration.saturating_sub(1));
                    playback.seek(position);
                    if matches!(command, PlaybackCommand::Jump(_)) {
                        playback.play()?;
                    }
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.ensure_ticker(window, cx);
                self.sync_timeline(window, cx);
            }
            Err(error) => {
                self.report(error);
                self.sync_timeline(window, cx);
            }
        }
        cx.notify();
    }

    fn reset_timeline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scrubbing = false;
        self.timeline
            .update(cx, |slider, cx| slider.set_value(0., window, cx));
    }

    fn sync_timeline(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scrubbing {
            return;
        }
        let value = self
            .playback
            .as_ref()
            .zip(self.selected_meeting())
            .filter(|((id, _), meeting)| *id == meeting.id && meeting.duration_ms != 0)
            .map_or(0., |((_, playback), meeting)| {
                let position = playback.position_ms(meeting.duration_ms);
                (1000. * position as f64 / meeting.duration_ms as f64) as f32
            });
        self.timeline.update(cx, |slider, cx| {
            if slider.value() != SliderValue::Single(value) {
                slider.set_value(value, window, cx);
            }
        });
    }

    fn ensure_ticker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                executor.timer(Duration::from_millis(250)).await;
                let active = weak
                    .update_in(cx, |this, window, cx| {
                        if let Some((_, capture)) = &mut this.capture {
                            if capture.writer_stopped() {
                                this.finish(window, cx);
                            } else {
                                capture.sample_levels();
                            }
                        }
                        if this
                            .pending_save
                            .as_ref()
                            .is_some_and(|(_, save)| save.writer.is_finished())
                            && let Some((id, result)) = this.complete_save()
                        {
                            match result {
                                Ok(())
                                    if this
                                        .library
                                        .transcription_ready(this.settings.vad_enabled()) =>
                                {
                                    this.start_transcript(id, cx)
                                }
                                Ok(()) => {
                                    if this.selected == Some(id) && !this.preferences {
                                        this.tab = Tab::Transcript;
                                    }
                                }
                                Err(error) => {
                                    this.errors.insert(id, format!("{error:#}"));
                                }
                            }
                        }
                        this.sync_timeline(window, cx);
                        let active = this.capture.is_some()
                            || this.pending_save.is_some()
                            || this
                                .playback
                                .as_ref()
                                .is_some_and(|(_, playback)| playback.is_playing());
                        this.ticking = active;
                        cx.notify();
                        active
                    })
                    .unwrap_or(false);
                if !active {
                    break;
                }
            }
        })
        .detach();
    }
}
