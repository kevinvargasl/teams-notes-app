use std::{
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

pub(crate) const MODEL_FILE: &str = "ggml-large-v3-turbo-q5_0.bin";
pub(crate) const VAD_MODEL_FILE: &str = "ggml-silero-v5.1.2.bin";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Provider {
    Codex,
    Copilot,
    Claude,
}

impl Provider {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Copilot => "GitHub Copilot",
            Self::Claude => "Claude Code",
        }
    }

    pub(crate) fn executable(self) -> Option<PathBuf> {
        let mut paths: Vec<_> = std::env::var_os("PATH")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default();
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            paths.push(home.join(".local/bin"));
            paths.push(home.join(".cargo/bin"));
            paths.push(home.join(".volta/bin"));
        }
        paths.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        let name = match self {
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::Claude => "claude",
        };
        paths.into_iter().map(|dir| dir.join(name)).find(|path| {
            use std::os::unix::fs::PermissionsExt;
            path.is_absolute()
                && path
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    }
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum TranscriptionMode {
    Greedy,
    #[default]
    BeamSearch,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub(crate) dark: Option<bool>,
    pub(crate) provider: Option<Provider>,
    pub(crate) automatic: bool,
    pub(crate) automatic_markers: bool,
    pub(crate) transcription_mode: TranscriptionMode,
    pub(crate) vad_enabled: Option<bool>,
    pub(crate) noise_reduction: bool,
    pub(crate) detect_teams_call_end: bool,
    pub(crate) summary_prompt: Option<String>,
    pub(crate) markers_prompt: Option<String>,
    pub(crate) codex: AgentPreferences,
    pub(crate) copilot: AgentPreferences,
    pub(crate) claude: AgentPreferences,
    pub(crate) meeting_order: Vec<Uuid>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dark: None,
            provider: None,
            automatic: false,
            automatic_markers: false,
            transcription_mode: TranscriptionMode::default(),
            vad_enabled: None,
            noise_reduction: true,
            detect_teams_call_end: true,
            summary_prompt: None,
            markers_prompt: None,
            codex: AgentPreferences::default(),
            copilot: AgentPreferences::default(),
            claude: AgentPreferences::default(),
            meeting_order: Vec::new(),
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct AgentPreferences {
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
}

impl Settings {
    pub(crate) fn vad_enabled(&self) -> bool {
        self.vad_enabled.unwrap_or(false)
    }

    pub(crate) fn agent(&self, provider: Provider) -> &AgentPreferences {
        match provider {
            Provider::Codex => &self.codex,
            Provider::Copilot => &self.copilot,
            Provider::Claude => &self.claude,
        }
    }

    pub(crate) fn agent_mut(&mut self, provider: Provider) -> &mut AgentPreferences {
        match provider {
            Provider::Codex => &mut self.codex,
            Provider::Copilot => &mut self.copilot,
            Provider::Claude => &mut self.claude,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Meeting {
    pub(crate) id: Uuid,
    pub(crate) title: String,
    pub(crate) created: u64,
    pub(crate) duration_ms: u64,
    pub(crate) markers: Vec<Marker>,
    pub(crate) recording_warning: Option<String>,
    pub(crate) transcript: Option<Arc<Vec<Segment>>>,
    pub(crate) summary: Option<Summary>,
    #[serde(default)]
    pub(crate) summary_stale: bool,
    #[serde(default)]
    pub(crate) markers_stale: bool,
}

impl Meeting {
    pub(crate) fn new(title: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            title,
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            duration_ms: 0,
            markers: Vec::new(),
            recording_warning: None,
            transcript: None,
            summary: None,
            summary_stale: false,
            markers_stale: false,
        }
    }

    pub(crate) fn replace_generated_markers(&mut self, markers: Vec<Marker>) {
        self.markers.retain(|marker| !marker.generated);
        self.markers.extend(markers);
        self.markers.sort_by_key(|marker| marker.ms);
        self.markers_stale = false;
    }

    pub(crate) fn delete_transcript_block(&mut self, ids: std::ops::RangeInclusive<usize>) {
        if let Some(segments) = &mut self.transcript {
            Arc::make_mut(segments).retain(|segment| !ids.contains(&segment.id));
            self.mark_transcript_outputs_stale();
        }
    }

    pub(crate) fn edit_transcript_block(
        &mut self,
        ids: std::ops::RangeInclusive<usize>,
        text: String,
    ) {
        let Some(segments) = &mut self.transcript else {
            return;
        };
        let mut block = Arc::make_mut(segments)
            .iter_mut()
            .filter(|segment| ids.contains(&segment.id));
        let Some(first) = block.next() else { return };
        first.text = text;
        first.edited_block_end = Some(*ids.end());
        // Keep the original segment IDs and audio positions for existing references.
        for segment in block {
            segment.text.clear();
        }
        self.mark_transcript_outputs_stale();
    }

    fn mark_transcript_outputs_stale(&mut self) {
        self.summary_stale = self.summary.is_some();
        self.markers_stale = self.markers.iter().any(|marker| marker.generated);
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Marker {
    pub(crate) id: Uuid,
    pub(crate) ms: u64,
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) generated: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) enum AudioSource {
    Mic,
    Teams,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Segment {
    pub(crate) id: usize,
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) source: AudioSource,
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) edited_block_end: Option<usize>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Summary {
    pub(crate) provider: Provider,
    pub(crate) content: SummaryContent,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct SummaryContent {
    pub(crate) summary: String,
    pub(crate) decisions: Vec<ReferencedText>,
    pub(crate) actions: Vec<ActionItem>,
    pub(crate) questions: Vec<ReferencedText>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ReferencedText {
    pub(crate) text: String,
    pub(crate) segment_ids: Vec<usize>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ActionItem {
    pub(crate) text: String,
    pub(crate) owner: Option<String>,
    pub(crate) deadline: Option<String>,
    pub(crate) segment_ids: Vec<usize>,
}

#[derive(Deserialize)]
pub(crate) struct MeetingEntry {
    pub(crate) id: Uuid,
    pub(crate) title: String,
    pub(crate) created: u64,
    pub(crate) duration_ms: u64,
    #[serde(skip)]
    pub(crate) loaded: Option<Meeting>,
    #[serde(skip)]
    pub(crate) search_text: Arc<OnceLock<String>>,
}

impl MeetingEntry {
    pub(crate) fn from_meeting(meeting: Meeting) -> Self {
        Self {
            id: meeting.id,
            title: meeting.title.clone(),
            created: meeting.created,
            duration_ms: meeting.duration_ms,
            loaded: Some(meeting),
            search_text: Arc::default(),
        }
    }

    pub(crate) fn load(&mut self, library: &Library) -> Result<&Meeting> {
        if self.loaded.is_none() {
            let mut meeting = library.read_meeting(self.id)?;
            meeting.duration_ms = self.duration_ms;
            self.loaded = Some(meeting);
        }
        self.loaded.as_ref().context("No se pudo abrir la reunión")
    }
}

#[derive(Clone)]
pub(crate) struct Library {
    root: PathBuf,
}

#[derive(Default)]
pub(crate) struct LoadedMeetings {
    pub(crate) meetings: Vec<MeetingEntry>,
    pub(crate) errors: Vec<String>,
}

impl Library {
    pub(crate) fn open() -> Result<Self> {
        let home = std::env::var_os("HOME").context("No se encontró tu carpeta de usuario")?;
        let root = PathBuf::from(home).join("Library/Application Support/Reuniones");
        fs::create_dir_all(root.join("meetings"))?;
        Ok(Self { root })
    }

    pub(crate) fn settings(&self) -> Result<Settings> {
        let path = self.root.join("settings.json");
        if path.try_exists()? {
            read_json(&path)
        } else {
            Ok(Settings::default())
        }
    }

    pub(crate) fn save_settings(&self, settings: &Settings) -> Result<()> {
        write_json(&self.root.join("settings.json"), settings)
    }

    pub(crate) fn meetings_dir(&self) -> PathBuf {
        self.root.join("meetings")
    }

    pub(crate) fn meeting_dir(&self, id: Uuid) -> PathBuf {
        self.meetings_dir().join(id.to_string())
    }

    pub(crate) fn model_path(&self) -> PathBuf {
        self.root.join(MODEL_FILE)
    }

    pub(crate) fn vad_model_path(&self) -> PathBuf {
        self.root.join(VAD_MODEL_FILE)
    }

    pub(crate) fn transcription_ready(&self, use_vad: bool) -> bool {
        self.model_path().is_file() && (!use_vad || self.vad_model_path().is_file())
    }

    pub(crate) fn meetings(&self) -> Result<LoadedMeetings> {
        let directory = self.meetings_dir();
        let mut loaded = LoadedMeetings::default();
        for entry in fs::read_dir(&directory)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    loaded.errors.push(format!(
                        "No se pudo leer una entrada en {}: {error}",
                        directory.display()
                    ));
                    continue;
                }
            };
            let folder = entry.path();
            if folder.is_dir() {
                match read_json::<MeetingEntry>(&folder.join("meeting.json")) {
                    Ok(mut meeting) => {
                        if meeting.duration_ms == 0 {
                            meeting.duration_ms =
                                crate::audio::playback_duration_ms(&folder).unwrap_or(0);
                        }
                        loaded.meetings.push(meeting);
                    }
                    Err(error) => loaded.errors.push(format!("{error:#}")),
                }
            }
        }
        loaded
            .meetings
            .sort_by_key(|meeting| std::cmp::Reverse(meeting.created));
        Ok(loaded)
    }

    fn read_meeting(&self, id: Uuid) -> Result<Meeting> {
        read_json(&self.meeting_dir(id).join("meeting.json"))
    }

    pub(crate) fn search_text(&self, id: Uuid) -> Result<String> {
        let meeting = self.read_meeting(id)?;
        let mut text = String::new();
        if let Some(segments) = meeting.transcript {
            for segment in segments.iter() {
                text.push_str(&segment.text.to_lowercase());
                text.push('\0');
            }
        }
        Ok(text)
    }

    pub(crate) fn save_meeting(&self, meeting: &Meeting) -> Result<()> {
        let path = self.meeting_dir(meeting.id);
        fs::create_dir_all(&path)?;
        write_json(&path.join("meeting.json"), meeting)
    }

    pub(crate) fn delete_meeting(&self, id: Uuid) -> Result<()> {
        fs::remove_dir_all(self.meeting_dir(id))?;
        Ok(())
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let context = || format!("No se pudo leer {}", path.display());
    let bytes = fs::read(path).with_context(context)?;
    serde_json::from_slice(&bytes).with_context(context)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .context("No se encontró la carpeta de destino")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::with_capacity(128 * 1024, temp.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{AudioSource, Library, Marker, Meeting, Segment, Settings};
    use std::sync::Arc;

    #[test]
    fn deleted_block_stays_out_of_the_saved_transcript_without_shifting_times() {
        let mut meeting = Meeting::new("Grabación de prueba".into());
        meeting.transcript = Some(Arc::new(
            (1..=4)
                .map(|id| Segment {
                    id,
                    start_ms: id as u64 * 1_000,
                    end_ms: id as u64 * 1_000 + 500,
                    source: AudioSource::Teams,
                    text: format!("Segmento {id}"),
                    edited_block_end: None,
                })
                .collect(),
        ));
        meeting.markers.push(Marker {
            id: uuid::Uuid::new_v4(),
            ms: 2_000,
            label: "Tema".into(),
            generated: true,
        });

        meeting.delete_transcript_block(2..=3);
        let saved = serde_json::to_vec(&meeting).unwrap();
        let restored: Meeting = serde_json::from_slice(&saved).unwrap();
        let segments = restored.transcript.unwrap();
        let positions: Vec<_> = segments.iter().map(|s| (s.id, s.start_ms)).collect();
        assert_eq!(positions, [(1, 1_000), (4, 4_000)]);
        assert!(restored.markers_stale);
        assert_eq!(restored.markers[0].ms, 2_000);
    }

    #[test]
    fn damaged_meeting_metadata_does_not_hide_other_meetings() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library {
            root: temp.path().into(),
        };
        let valid = Meeting::new("Reunión válida".into());
        library.save_meeting(&valid).unwrap();
        let damaged = library
            .meeting_dir(uuid::Uuid::new_v4())
            .join("meeting.json");
        std::fs::create_dir_all(damaged.parent().unwrap()).unwrap();
        std::fs::write(&damaged, b"{").unwrap();

        let loaded = library.meetings().unwrap();
        assert_eq!(loaded.meetings.len(), 1);
        assert_eq!(loaded.meetings[0].id, valid.id);
        assert_eq!(loaded.errors.len(), 1);
        assert!(loaded.errors[0].contains(damaged.to_str().unwrap()));
        assert_eq!(std::fs::read(damaged).unwrap(), b"{");
    }

    #[test]
    fn noise_reduction_defaults_on_and_preserves_saved_choice() {
        assert!(Settings::default().noise_reduction);
        let mut settings: Settings =
            serde_json::from_str(r#"{"dark":true,"automatic":true}"#).unwrap();
        assert!(settings.noise_reduction);
        settings.noise_reduction = false;
        let saved = serde_json::to_string(&settings).unwrap();
        let restored: Settings = serde_json::from_str(&saved).unwrap();
        assert!(!restored.noise_reduction);
        assert_eq!(restored.dark, Some(true));
        assert!(restored.automatic);
    }
}
