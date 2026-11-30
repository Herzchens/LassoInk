#[cfg(not(target_os = "windows"))]
compile_error!("The LassoInk Gate 0 probe is Windows-only.");

mod benchmark;
mod canvas;
mod convert;
#[allow(dead_code)]
mod correction;
mod export;
#[allow(dead_code)]
mod journal;
mod process_cpu;
mod project_dialog;
mod project_runtime;
#[allow(dead_code)]
mod provider_protocol;
mod session;
mod user_data;
mod win32_pointer;
mod windows_clipboard;
mod wintab;

use canvas::{
    CORRECTION_PANE_PADDING_PX, CORRECTION_PANE_ROW_HEIGHT_PX, CORRECTION_PANE_WIDTH_PX,
    CanvasInputTracker, CanvasOrigin, CanvasRect, CanvasScene, CanvasTool,
    CanvasToolCaptureContext, CanvasToolGestureTracker, CanvasToolIntent, CanvasViewport,
    DirectCaptureEvent, GdiTextAdvanceCache, paint_gdi_with_side_pane,
};
use convert::{
    ConvertPreparationError, ConvertPreparationTask, LocalConvertProviderV1, PreparedConversionV1,
    projection_from_execution, same_generated_raster_output,
};
use correction::{CorrectionSession, CorrectionTextEditor};
#[cfg(test)]
use journal::read_journal;
use journal::{
    EditCommand, JournalEvent, JournalHeader, JournalMetadata, JournalOpenCandidate, JournalRecord,
    JournalReplayState, JournalStorageLimit, JournalWriter, MetadataScope, ProjectStartupMode,
    RegionCorrectionActionV1, StartupSessionBatch, StoredRecognitionProjection,
    StrokeInterruptionReason, StrokeViewFrame, default_snapshot_path,
};
use process_cpu::{
    PROCESS_CPU_SCOPE, measure as measure_process_cpu, snapshot as process_cpu_snapshot,
};
use project_runtime::{
    CorrectionQueueError, ProjectQueueError, ProjectWriterAck, ProjectWriterHandle,
    ProjectionQueueError,
};
use provider_protocol::{
    ProviderErrorKind, ProviderExecution, ProviderSubmitError, ProviderWorkerHandle,
    ProviderWorkerPoll, RecognitionRequestV1, validate_result_for_current_view,
};
use session::{SessionWriter, default_session_path, read_report};
#[cfg(test)]
use std::sync::atomic::AtomicU8;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    error::Error,
    ffi::OsStr,
    io,
    ops::Range,
    path::{Path, PathBuf},
    process,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use unicode_segmentation::UnicodeSegmentation;
use win32_pointer::{
    CaptureMode, CaptureSource, LifecycleEventKind, LifecycleEventRecord, ModalNativeObserver,
    ModalNativeObserverError, ModalObservationFence, MouseMessageOrigin, PointerMessageKind,
    ProbeRecord, ProbeState, ProbeSummary, PublicEventCapability, PublicWinitEventData,
    PublicWinitEventRecord, SessionOutputStage, StorageLimit, WintabPacketTimeMode, WintabStatus,
};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, MouseButton, MouseScrollDelta, StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::{Window, WindowId},
};
use wintab::{WT_DEFBASE, WintabCapture, WintabControlObserver};

const STATUS: &str = "LassoInk M3: canonical capture lock is Direct WM_POINTER/GetPointerPenInfoHistory + Windows Ink ON; diagnostics elsewhere do not requalify it";
const CONVERT_POLICY: &str = "F4 Convert requires an explicit local --provider-config; no provider is selected by default. Gate 0 remains PROVISIONAL PASS with criterion-8 capture CPU and physical pen-to-display latency debt partial and nonblocking.";
const STORAGE_POLICY: &str = "Canonical project journals and local diagnostic TSV output are stored separately; diagnostic output failure does not stop a healthy project journal.";
const TITLE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const EVENT_LOOP_WAKE_MARKER_THRESHOLD_NS: u128 = 50_000_000;
const MAX_UI_POINTER_OWNERS: usize = 32;
const MAX_DIRECT_CANVAS_POINTER_OWNERS: usize = 256;
const CORRECTION_PANE_MAX_EDITOR_ROWS: usize = 4;
const MAX_DEFERRED_PANE_ACTIONS: usize = 32;

fn export_error_summary(error: export::ExportError) -> &'static str {
    match error {
        export::ExportError::Cancelled => "canceled",
        export::ExportError::InvalidTarget => "invalid destination",
        export::ExportError::InvalidSelection => "invalid selection",
        export::ExportError::StaleSource => "source changed",
        export::ExportError::InvalidText => "text is not supported by this format",
        export::ExportError::InkUnavailable => "selected ink is unavailable",
        export::ExportError::AllocationFailed => "memory bound exceeded",
        export::ExportError::OutputTooLarge => "output bound exceeded",
        export::ExportError::DestinationExists => "destination already exists",
        export::ExportError::IoFailure => "serialization or write failed",
        export::ExportError::NoFormatsRequested => "no format is selected",
        export::ExportError::IncompleteOutputSet => "a requested file was missing",
    }
}

#[cfg(test)]
pub(crate) fn require_native_ui_test_opt_in() {
    fn env_is(key: &str, expected: &str) -> bool {
        std::env::var(key).is_ok_and(|actual| actual == expected)
    }

    let hosted_event =
        env_is("GITHUB_EVENT_NAME", "push") || env_is("GITHUB_EVENT_NAME", "pull_request");
    assert!(
        cfg!(target_os = "windows")
            && env_is("LASSOINK_RUN_NATIVE_UI_TESTS", "1")
            && env_is("CI", "true")
            && env_is("GITHUB_ACTIONS", "true")
            && env_is("RUNNER_ENVIRONMENT", "github-hosted")
            && env_is("RUNNER_OS", "Windows")
            && env_is("GITHUB_REPOSITORY", "Herzchens/LassoInk")
            && hosted_event,
        "native Win32/Winit tests require the explicit isolated GitHub Actions Windows job opt-in"
    );
}

struct ProbeApp {
    window: Option<Window>,
    focused: Option<bool>,
    client_size: Option<(u32, u32)>,
    last_title: Option<String>,
    last_title_update: Option<Instant>,
    startup_error: Option<String>,
    capture_mode: CaptureMode,
    app_clock_origin: Instant,
    probe_state: Rc<RefCell<ProbeState>>,
    wintab: Rc<RefCell<WintabCapture>>,
    wintab_control_observer: Option<WintabControlObserver>,
    wintab_control_pending: Arc<AtomicBool>,
    session_writer: Option<SessionWriter>,
    session_path: Option<PathBuf>,
    session_writer_failed: bool,
    diagnostics_status: Option<String>,
    project_writer: Option<ProjectWriterHandle>,
    read_only_project: Option<journal::ReadOnlyProject>,
    project_path: PathBuf,
    project_journal_id: String,
    local_convert_provider: Option<LocalConvertProviderV1>,
    provider_worker: Option<ProviderWorkerHandle>,
    pending_convert: Option<PendingConvert>,
    #[cfg(test)]
    last_provider_error_code: Option<String>,
    // Test-only injection; the real thread-local poison bit is never reset.
    #[cfg(test)]
    injected_modal_observer_poison: bool,
    // Test-only replacement for choosing a native close prompt response.
    #[cfg(test)]
    poisoned_close_choice_override: Option<project_dialog::CloseChoice>,
    #[cfg(test)]
    project_capacity_close_choice_override: Option<project_dialog::CloseChoice>,
    #[cfg(test)]
    project_window_launch_override: Option<Vec<bool>>,
    #[cfg(test)]
    read_only_gui_observed: Option<Arc<AtomicU8>>,
    correction_session: Option<CorrectionSession>,
    pending_correction: Option<PendingCorrectionWrite>,
    pending_export: Option<PendingExport>,
    export_formats: export::ExportFormats,
    next_correction_id: u64,
    correction_focus: CorrectionPaneFocus,
    correction_panel_status: String,
    provider_config_path_editor: CorrectionTextEditor,
    provider_id_editor: CorrectionTextEditor,
    export_path_editor: CorrectionTextEditor,
    direct_ui_pointer_owners: DirectUiPointerOwnerTracker,
    deferred_pane_actions: Vec<CorrectionPaneAction>,
    correction_pane_scroll: CorrectionPaneScrollOffsets,
    pane_text_measurements: GdiTextAdvanceCache,
    correction_editor_browse_mode: bool,
    correction_mouse_selection_anchor: Option<usize>,
    correction_mouse_selecting: bool,
    alt_graph_active: bool,
    next_convert_generation: u64,
    project_generation: u64,
    convert_view_generation: u64,
    active_session_id: String,
    active_config_id: String,
    direct_input_tracker: CanvasInputTracker,
    canvas_tool_gesture_tracker: CanvasToolGestureTracker,
    deferred_canvas_intents: Vec<CanvasToolIntent>,
    last_project_message_sequence: u64,
    pending_record_cursor: PendingRecordCursor,
    next_project_batch_id: u64,
    deferred_capture_batch: Option<(u64, u64, Vec<DirectCaptureEvent>)>,
    unwritten_capture_batches: Vec<UnwrittenCaptureBatch>,
    project_capacity_recovery: Option<ProjectCapacityRecovery>,
    project_incomplete_reason: Option<String>,
    project_recovery_note: Option<String>,
    historical_interrupted_strokes_at_start: usize,
    controlled_stall: ControlledStallTrigger,
    canvas_scene: CanvasScene,
    canvas_viewport: CanvasViewport,
    canvas_origin: Option<CanvasOrigin>,
    canvas_dpi_scale_factor: f64,
    canvas_cursor_client: Option<(f64, f64)>,
    canvas_modifiers: ModifiersState,
    canvas_selection_drag_start: Option<(f64, f64)>,
    canvas_move_drag_start: Option<(f64, f64)>,
    canvas_pan_drag_last: Option<(f64, f64)>,
    canvas_status: String,
    close_state: CloseState,
    close_after_correction_ack: bool,
    project_finish_result: Option<Result<(), String>>,
    owned_dialog_open: bool,
    modal_native_observer: Option<ModalNativeObserver>,
    pending_close_choice_resolution: Option<CloseChoiceResolution>,
    poisoned_close_prompt_pending: bool,
    poisoned_close_recovery_active: bool,
    project_writer_stopped_with_deferred_batch: bool,
    deferred_owned_modal_request: Option<DeferredOwnedModalRequest>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CloseState {
    Open,
    AwaitingCorrectionSave,
    Draining,
    FinishingProject,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CloseRequestPlan {
    WaitForCapturedBatch,
    WaitForCorrectionWrite,
    AskForChoice,
    BeginShutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CloseChoiceResolution {
    Save,
    Discard,
    Cancel,
    RequireImeResolution,
    BeginShutdown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClosePromptMode {
    GuardedOwnedModal,
    PoisonedCloseRecovery,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OwnedModalError {
    AlreadyOpen,
    ActiveInteraction,
    PendingCapture,
    ObservationUnavailable,
    OwnershipBoundaryFailed,
}

enum DeferredOwnedModalRequest {
    ProjectDialog { open_existing: bool },
    CloseChoice,
    Error { title: String, message: String },
}

impl OwnedModalError {
    fn status(self) -> &'static str {
        match self {
            Self::AlreadyOpen => "Another project dialog is already active.",
            Self::ActiveInteraction => {
                "Finish the active pen, canvas gesture, or text composition and refocus this window before opening a dialog."
            }
            Self::PendingCapture => {
                "Captured input is still being saved; the dialog will open when it finishes."
            }
            Self::ObservationUnavailable => {
                "Pen input could not be checked safely; no dialog was opened."
            }
            Self::OwnershipBoundaryFailed => {
                "Pen input ownership could not be confirmed; project capture was stopped safely."
            }
        }
    }
}

fn close_request_plan(
    has_deferred_capture: bool,
    has_pending_correction: bool,
    has_dirty_correction: bool,
    has_ime_preedit: bool,
) -> CloseRequestPlan {
    if has_deferred_capture {
        CloseRequestPlan::WaitForCapturedBatch
    } else if has_pending_correction {
        CloseRequestPlan::WaitForCorrectionWrite
    } else if has_dirty_correction || has_ime_preedit {
        CloseRequestPlan::AskForChoice
    } else {
        CloseRequestPlan::BeginShutdown
    }
}

fn resolve_close_choice(
    choice: project_dialog::CloseChoice,
    has_dirty_correction: bool,
    has_ime_preedit: bool,
) -> CloseChoiceResolution {
    match choice {
        project_dialog::CloseChoice::Cancel => CloseChoiceResolution::Cancel,
        project_dialog::CloseChoice::Discard => CloseChoiceResolution::Discard,
        project_dialog::CloseChoice::Save if has_ime_preedit => {
            CloseChoiceResolution::RequireImeResolution
        }
        project_dialog::CloseChoice::Save if has_dirty_correction => CloseChoiceResolution::Save,
        project_dialog::CloseChoice::Save => CloseChoiceResolution::BeginShutdown,
    }
}

struct RunOptions {
    capture_mode: CaptureMode,
    session_path: Option<PathBuf>,
    project_path: PathBuf,
    open_project: bool,
    metadata: BTreeMap<String, String>,
    controlled_stall_ms: Option<u64>,
    provider_config_path: Option<PathBuf>,
    provider_selection_id: Option<String>,
    #[cfg(test)]
    read_only_gui_observed: Option<Arc<AtomicU8>>,
}

struct PendingConvert {
    generation: u64,
    project_generation: u64,
    view_generation: u64,
    cancelled: bool,
    selected_strokes_in_ui_order: Vec<journal::StrokeRef>,
    line_id: String,
    request: Option<RecognitionRequestV1>,
    ink_binding: Option<journal::ProjectionInkBindingV1>,
    generated_raster: Option<journal::GeneratedRasterProvenanceV1>,
    phase: PendingConvertPhase,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingExportProjectionContext {
    projection_id: String,
    ink_binding: journal::ProjectionInkBindingV1,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReadOnlyExportSnapshotIdentity {
    journal_id: String,
    schema_version: u32,
    source_prefix_bytes: u64,
    source_prefix_fingerprint: u64,
    source_file_bytes: u64,
    source_last_sequence: u64,
    source_logical_revision: u64,
}

impl ReadOnlyExportSnapshotIdentity {
    fn from_project(project: &journal::ReadOnlyProject) -> Self {
        Self {
            journal_id: project.header.journal_id.clone(),
            schema_version: project.schema_version,
            source_prefix_bytes: project.valid_prefix_bytes,
            source_prefix_fingerprint: project.prefix_fingerprint,
            source_file_bytes: project.file_bytes,
            source_last_sequence: project.state.last_sequence,
            source_logical_revision: project.state.logical_revision,
        }
    }

    fn matches_project(&self, project: &journal::ReadOnlyProject) -> bool {
        self == &Self::from_project(project)
    }
}

#[derive(Clone, Debug)]
enum PendingExportSource {
    Projection {
        projection_id: String,
        ink_binding: journal::ProjectionInkBindingV1,
    },
    // This optional prior session is only an invalidation guard; ink-only
    // bundle construction receives no projection or transcript identity.
    InkOnly {
        prior_projection: Option<PendingExportProjectionContext>,
    },
    ReadOnlyVerified {
        snapshot: ReadOnlyExportSnapshotIdentity,
        source: Box<PendingExportSource>,
    },
}

struct PendingExport {
    batch_id: u64,
    target_path: PathBuf,
    formats: export::ExportFormats,
    source: PendingExportSource,
    read_only_lease: Option<journal::ReadOnlyLeaseToken>,
    selected_strokes: Vec<journal::StrokeRef>,
    project_generation: u64,
    view_generation: u64,
    cancelled: Arc<AtomicBool>,
    result_receiver: Option<std::sync::mpsc::Receiver<Result<(), export::ExportRequestError>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    completed_result: Option<Result<(), export::ExportRequestError>>,
}

impl Drop for PendingExport {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn export_context_matches(
    pending: &PendingExport,
    project_generation: u64,
    view_generation: u64,
    projection_id: Option<&str>,
    ink_binding: Option<&journal::ProjectionInkBindingV1>,
    selected_strokes: Option<&[journal::StrokeRef]>,
) -> bool {
    let source = match &pending.source {
        PendingExportSource::ReadOnlyVerified { source, .. } => source.as_ref(),
        source => source,
    };
    let source_matches = match source {
        PendingExportSource::Projection {
            projection_id: expected_projection_id,
            ink_binding: expected_binding,
        } => {
            projection_id == Some(expected_projection_id.as_str())
                && ink_binding == Some(expected_binding)
        }
        PendingExportSource::InkOnly { prior_projection } => {
            match (prior_projection, projection_id, ink_binding) {
                (None, None, None) => true,
                (Some(expected), Some(current_id), Some(current_binding)) => {
                    expected.projection_id.as_str() == current_id
                        && &expected.ink_binding == current_binding
                }
                _ => false,
            }
        }
        PendingExportSource::ReadOnlyVerified { .. } => false,
    };
    pending.project_generation == project_generation
        && pending.view_generation == view_generation
        && source_matches
        && selected_strokes == Some(pending.selected_strokes.as_slice())
}

fn unwrap_export_state(state: Arc<journal::JournalReplayState>) -> journal::JournalReplayState {
    match Arc::try_unwrap(state) {
        Ok(state) => state,
        Err(state) => state.as_ref().clone(),
    }
}

enum PendingConvertPhase {
    Transitioning,
    QueueSnapshotForPreparation {
        batch_id: u64,
    },
    SnapshotForPreparation {
        batch_id: u64,
    },
    Preparing {
        task: Box<ConvertPreparationTask>,
        revalidate: Option<Box<ProviderExecution>>,
    },
    ProviderRunning,
    SnapshotForValidation {
        batch_id: u64,
        execution: Box<ProviderExecution>,
    },
    QueueSnapshotForValidation {
        batch_id: u64,
        execution: Box<ProviderExecution>,
    },
    QueueProjectionCommit {
        batch_id: u64,
        app_arrival_elapsed_ns: u128,
        projection: Box<journal::RecognitionProjectionV1>,
    },
    Persisting {
        batch_id: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CorrectionPaneFocus {
    None,
    CorrectionEditor,
    ProviderConfigPath,
    ProviderId,
    ExportPath,
}

impl CorrectionPaneFocus {
    fn is_text_field(self) -> bool {
        self != Self::None
    }
}

struct PendingCorrectionWrite {
    batch_id: u64,
    correction: Box<journal::RegionCorrectionV1>,
    enqueued: bool,
}

struct UnwrittenCaptureBatch {
    batch_id: u64,
    events: Vec<DirectCaptureEvent>,
}

struct ProjectCapacityRecovery {
    limit: JournalStorageLimit,
    global_capacity_stop: bool,
}

impl ProjectCapacityRecovery {
    fn limit_label(&self) -> &'static str {
        match self.limit {
            JournalStorageLimit::RecordCount => "record-count",
            JournalStorageLimit::LineBytes => "journal-line-size",
            JournalStorageLimit::FileBytes => "journal-file-size",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirectUiPointerRoute {
    Canvas,
    Unowned,
    ModalOwned,
    CapacityExceeded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CorrectionPaneAction {
    NewProject,
    OpenProject,
    Convert,
    Save,
    Reset,
    Cancel,
    Copy,
    Export,
    ToggleMarkdown,
    ToggleHtml,
    ToggleDocx,
    TogglePdf,
    LoadProviderConfig,
}

#[derive(Default)]
struct DirectUiPointerOwnerTracker {
    ui_owned: HashMap<(isize, u32), Option<CorrectionPaneAction>>,
    canvas_owned: HashSet<(isize, u32)>,
    modal_owned: HashSet<(isize, u32)>,
    modal_quarantined: HashSet<(isize, u32)>,
    modal_pointer_owned: HashSet<u32>,
    modal_pointer_quarantined: HashSet<u32>,
    modal_mouse_suppression: HashSet<u32>,
    // One separately bounded overflow slot preserves the next UI contact;
    // further simultaneous pane contacts fail capture instead of changing owner.
    overflow_ui_owned: Option<((isize, u32), Option<CorrectionPaneAction>)>,
}

impl DirectUiPointerOwnerTracker {
    fn reconcile_modal_pointer_ids(&mut self, active_ids: &[u32], quarantined_ids: &[u32]) -> bool {
        if active_ids.len() > MAX_DIRECT_CANVAS_POINTER_OWNERS
            || quarantined_ids.len() > MAX_DIRECT_CANVAS_POINTER_OWNERS
            || self.modal_mouse_suppression.len().saturating_add(
                quarantined_ids
                    .iter()
                    .filter(|pointer_id| !self.modal_mouse_suppression.contains(pointer_id))
                    .count(),
            ) > MAX_DIRECT_CANVAS_POINTER_OWNERS
            || self
                .modal_pointer_owned
                .try_reserve(active_ids.len())
                .is_err()
            || self
                .modal_pointer_quarantined
                .try_reserve(quarantined_ids.len())
                .is_err()
            || self
                .modal_mouse_suppression
                .try_reserve(quarantined_ids.len())
                .is_err()
        {
            return false;
        }
        self.modal_pointer_owned.clear();
        self.modal_pointer_owned.extend(active_ids.iter().copied());
        self.modal_pointer_quarantined.clear();
        self.modal_pointer_quarantined
            .extend(quarantined_ids.iter().copied());
        self.modal_mouse_suppression
            .extend(quarantined_ids.iter().copied());
        true
    }

    fn modal_pointer_quarantine_snapshot(&self) -> Option<Vec<u32>> {
        let mut snapshot = Vec::new();
        snapshot
            .try_reserve_exact(self.modal_pointer_quarantined.len())
            .ok()?;
        snapshot.extend(self.modal_pointer_quarantined.iter().copied());
        Some(snapshot)
    }

    #[cfg(test)]
    fn retain_modal_contacts(
        &mut self,
        active_keys: &[(isize, u32)],
        seen_keys: &[(isize, u32)],
        pointer_ids: &[u32],
    ) -> bool {
        let new_active_keys = active_keys
            .iter()
            .filter(|key| !self.modal_owned.contains(key))
            .count();
        let new_seen_keys = seen_keys
            .iter()
            .filter(|key| !self.modal_quarantined.contains(key))
            .count();
        let mut new_pointer_ids = 0usize;
        for (index, pointer_id) in pointer_ids.iter().enumerate() {
            if !self.modal_mouse_suppression.contains(pointer_id)
                && !pointer_ids[..index].contains(pointer_id)
            {
                new_pointer_ids = new_pointer_ids.saturating_add(1);
            }
        }
        if self.modal_owned.len().saturating_add(new_active_keys) > MAX_DIRECT_CANVAS_POINTER_OWNERS
            || self.modal_quarantined.len().saturating_add(new_seen_keys)
                > MAX_DIRECT_CANVAS_POINTER_OWNERS
            || self
                .modal_mouse_suppression
                .len()
                .saturating_add(new_pointer_ids)
                > MAX_DIRECT_CANVAS_POINTER_OWNERS
            || self.modal_owned.try_reserve(new_active_keys).is_err()
            || self.modal_quarantined.try_reserve(new_seen_keys).is_err()
            || self
                .modal_mouse_suppression
                .try_reserve(new_pointer_ids)
                .is_err()
        {
            return false;
        }
        self.modal_owned.extend(active_keys.iter().copied());
        self.modal_quarantined.extend(seen_keys.iter().copied());
        self.modal_mouse_suppression
            .extend(pointer_ids.iter().copied());
        true
    }

    fn route_modal_continuation(&mut self, key: (isize, u32), kind: PointerMessageKind) -> bool {
        if self.modal_pointer_quarantined.contains(&key.1) {
            if kind == PointerMessageKind::Up {
                self.modal_pointer_owned.remove(&key.1);
                self.modal_mouse_suppression.insert(key.1);
            }
            return true;
        }
        if self.modal_quarantined.contains(&key) {
            if kind == PointerMessageKind::Up {
                self.modal_owned.remove(&key);
                self.modal_mouse_suppression.insert(key.1);
            }
            return true;
        }
        if !self.modal_owned.contains(&key) {
            let has_new_owner = self.canvas_owned.contains(&key)
                || self.ui_owned.contains_key(&key)
                || self
                    .overflow_ui_owned
                    .is_some_and(|(overflow_key, _)| overflow_key == key);
            if !self.modal_mouse_suppression.contains(&key.1) || has_new_owner {
                return false;
            }
            return true;
        }
        if kind == PointerMessageKind::Up {
            self.modal_owned.remove(&key);
            self.modal_mouse_suppression.insert(key.1);
        }
        true
    }

    fn has_modal_pointer_id(&self, pointer_id: u32) -> bool {
        self.modal_pointer_owned.contains(&pointer_id)
            || self.modal_pointer_quarantined.contains(&pointer_id)
            || self
                .modal_owned
                .iter()
                .any(|(_, active_pointer_id)| *active_pointer_id == pointer_id)
            || self.modal_mouse_suppression.contains(&pointer_id)
    }

    fn has_active_contact(&self) -> bool {
        !self.ui_owned.is_empty()
            || !self.canvas_owned.is_empty()
            || !self.modal_owned.is_empty()
            || !self.modal_pointer_owned.is_empty()
            || self.overflow_ui_owned.is_some()
    }

    fn has_active_non_canvas_contact(&self) -> bool {
        !self.ui_owned.is_empty()
            || !self.modal_owned.is_empty()
            || !self.modal_pointer_owned.is_empty()
            || self.overflow_ui_owned.is_some()
    }

    fn consume_modal_mouse_suppression(&mut self, pointer_id: u32) {
        self.modal_mouse_suppression.remove(&pointer_id);
    }

    fn release_modal_pointer_id(&mut self, pointer_id: u32) -> bool {
        let native_modal_active = self.modal_pointer_owned.remove(&pointer_id);
        let native_modal_quarantined = self.modal_pointer_quarantined.contains(&pointer_id);
        let active = self
            .modal_owned
            .iter()
            .any(|(_, active_pointer_id)| *active_pointer_id == pointer_id);
        let quarantined = self
            .modal_quarantined
            .iter()
            .any(|(_, quarantined_pointer_id)| *quarantined_pointer_id == pointer_id);
        let previously_suppressed = self.modal_mouse_suppression.contains(&pointer_id);
        self.modal_owned
            .retain(|(_, active_pointer_id)| *active_pointer_id != pointer_id);
        if active {
            self.modal_mouse_suppression.insert(pointer_id);
        }
        active
            || quarantined
            || previously_suppressed
            || native_modal_active
            || native_modal_quarantined
    }

    fn route_down(
        &mut self,
        key: (isize, u32),
        starts_in_ui: bool,
        action: Option<CorrectionPaneAction>,
    ) -> DirectUiPointerRoute {
        self.modal_pointer_owned.remove(&key.1);
        self.modal_pointer_quarantined.remove(&key.1);
        if self.modal_owned.contains(&key) {
            self.modal_owned.remove(&key);
        }
        self.modal_quarantined.remove(&key);
        if self.ui_owned.contains_key(&key)
            || self
                .overflow_ui_owned
                .is_some_and(|(overflow_key, _)| overflow_key == key)
        {
            return DirectUiPointerRoute::Unowned;
        }
        if self.canvas_owned.contains(&key) {
            return DirectUiPointerRoute::Canvas;
        }
        if !starts_in_ui {
            if self.canvas_owned.len() >= MAX_DIRECT_CANVAS_POINTER_OWNERS {
                return DirectUiPointerRoute::CapacityExceeded;
            }
            self.canvas_owned.insert(key);
            return DirectUiPointerRoute::Canvas;
        }
        if self.ui_owned.len() < MAX_UI_POINTER_OWNERS {
            self.ui_owned.insert(key, action);
            DirectUiPointerRoute::Unowned
        } else if self.overflow_ui_owned.is_none() {
            self.overflow_ui_owned = Some((key, action));
            DirectUiPointerRoute::Unowned
        } else {
            DirectUiPointerRoute::CapacityExceeded
        }
    }

    fn route_continuation(
        &mut self,
        key: (isize, u32),
        kind: PointerMessageKind,
        action_at_release: Option<CorrectionPaneAction>,
    ) -> (DirectUiPointerRoute, Option<CorrectionPaneAction>) {
        if self.route_modal_continuation(key, kind) {
            return (DirectUiPointerRoute::ModalOwned, None);
        }
        let saved_action = self.ui_owned.get(&key).copied().or_else(|| {
            self.overflow_ui_owned
                .filter(|(overflow_key, _)| *overflow_key == key)
                .map(|(_, action)| action)
        });
        let ui_owned = self.ui_owned.contains_key(&key)
            || self
                .overflow_ui_owned
                .is_some_and(|(overflow_key, _)| overflow_key == key);
        let completed_action = if kind == PointerMessageKind::Up {
            saved_action
                .filter(|saved| saved.is_some() && *saved == action_at_release)
                .flatten()
        } else {
            None
        };
        if kind == PointerMessageKind::Up {
            self.ui_owned.remove(&key);
            self.canvas_owned.remove(&key);
            if self
                .overflow_ui_owned
                .is_some_and(|(overflow_key, _)| overflow_key == key)
            {
                self.overflow_ui_owned = None;
            }
        }
        let route = if ui_owned {
            DirectUiPointerRoute::Unowned
        } else {
            DirectUiPointerRoute::Canvas
        };
        (route, completed_action)
    }

    fn release_pointer_id(&mut self, pointer_id: u32) -> DirectUiPointerRoute {
        let was_modal_owned = self.release_modal_pointer_id(pointer_id);
        let was_canvas_owned = self
            .canvas_owned
            .iter()
            .any(|(_, tracked_pointer_id)| *tracked_pointer_id == pointer_id);
        let was_ui_owned = self
            .ui_owned
            .keys()
            .any(|(_, tracked_pointer_id)| *tracked_pointer_id == pointer_id)
            || self
                .overflow_ui_owned
                .is_some_and(|((_, tracked_pointer_id), _)| tracked_pointer_id == pointer_id);
        self.ui_owned
            .retain(|(_, tracked_pointer_id), _| *tracked_pointer_id != pointer_id);
        self.canvas_owned
            .retain(|(_, tracked_pointer_id)| *tracked_pointer_id != pointer_id);
        if self
            .overflow_ui_owned
            .is_some_and(|((_, tracked_pointer_id), _)| tracked_pointer_id == pointer_id)
        {
            self.overflow_ui_owned = None;
        }
        self.canvas_owned
            .retain(|(_, tracked_pointer_id)| *tracked_pointer_id != pointer_id);
        if was_canvas_owned {
            DirectUiPointerRoute::Canvas
        } else if was_ui_owned {
            DirectUiPointerRoute::Unowned
        } else if was_modal_owned {
            DirectUiPointerRoute::ModalOwned
        } else {
            DirectUiPointerRoute::Canvas
        }
    }

    fn clear(&mut self) {
        self.ui_owned.clear();
        self.canvas_owned.clear();
        self.overflow_ui_owned = None;
    }

    #[cfg(test)]
    fn has_pending_action(&self, action: CorrectionPaneAction) -> bool {
        self.ui_owned
            .values()
            .any(|pending| *pending == Some(action))
            || self
                .overflow_ui_owned
                .is_some_and(|(_, pending)| pending == Some(action))
    }

    fn has_pending_direct_action(&self) -> bool {
        self.ui_owned.values().any(|pending| pending.is_some())
            || self
                .overflow_ui_owned
                .is_some_and(|(_, pending)| pending.is_some())
    }

    fn has_active_canvas_pointer(&self) -> bool {
        !self.canvas_owned.is_empty()
    }

    fn observe_lifecycle(&mut self, kind: LifecycleEventKind, pointer_id: Option<u32>) {
        if kind == LifecycleEventKind::WindowFocusLost {
            self.clear();
        } else if matches!(
            kind,
            LifecycleEventKind::DirectPointerLeave
                | LifecycleEventKind::DirectPointerEnter
                | LifecycleEventKind::DirectPointerCaptureChanged
                | LifecycleEventKind::DirectPointerDeviceChanged
                | LifecycleEventKind::DirectPointerDeviceInRange
                | LifecycleEventKind::DirectPointerDeviceOutOfRange
        ) {
            if let Some(pointer_id) = pointer_id {
                self.release_pointer_id(pointer_id);
            } else {
                self.clear();
            }
        }
    }
}

#[derive(Default)]
struct CorrectionPaneLayout {
    lines: Vec<String>,
    editor_rows: Option<Range<usize>>,
    editor_grapheme_ranges: Vec<Range<usize>>,
    editor_row_hit_offsets: Vec<Vec<i32>>,
    action_row: Option<usize>,
    action_hit_targets: Vec<(Range<i32>, CorrectionPaneAction)>,
    project_action_row: Option<usize>,
    project_action_hit_targets: Vec<(Range<i32>, CorrectionPaneAction)>,
    format_row: Option<usize>,
    format_hit_targets: Vec<(Range<i32>, CorrectionPaneAction)>,
    scroll_regions: Vec<CorrectionPaneScrollRegion>,
    inline_editor_rows: Vec<InlineEditorRowLayout>,
    provider_path_row: Option<usize>,
    provider_id_row: Option<usize>,
    load_config_row: Option<usize>,
    export_path_row: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InlineEditorField {
    ProviderConfigPath,
    ProviderId,
    ExportPath,
}

#[derive(Clone, Debug)]
struct InlineEditorRowLayout {
    field: InlineEditorField,
    row_index: usize,
    visible_graphemes: Range<usize>,
    boundary_x: Vec<i32>,
}

#[derive(Clone, Debug)]
struct MeasuredPaneTextRow {
    text: String,
    grapheme_range: Range<usize>,
}

type MeasuredEditorDisplayRow = (String, Range<usize>, Vec<i32>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CorrectionPaneTextSection {
    Status,
    ProviderDetails,
    ProviderOutput,
    SavedText,
    EffectiveText,
    Draft,
    ImePreview,
}

#[derive(Clone, Debug)]
struct CorrectionPaneScrollRegion {
    section: CorrectionPaneTextSection,
    row_range: Range<usize>,
    total_rows: usize,
    visible_rows: usize,
}

#[derive(Default)]
struct CorrectionPaneScrollOffsets {
    status: usize,
    provider_details: usize,
    provider_output: usize,
    saved_text: usize,
    effective_text: usize,
    draft: usize,
    ime_preview: usize,
}

impl CorrectionPaneScrollOffsets {
    fn get(&self, section: CorrectionPaneTextSection) -> usize {
        match section {
            CorrectionPaneTextSection::Status => self.status,
            CorrectionPaneTextSection::ProviderDetails => self.provider_details,
            CorrectionPaneTextSection::ProviderOutput => self.provider_output,
            CorrectionPaneTextSection::SavedText => self.saved_text,
            CorrectionPaneTextSection::EffectiveText => self.effective_text,
            CorrectionPaneTextSection::Draft => self.draft,
            CorrectionPaneTextSection::ImePreview => self.ime_preview,
        }
    }

    fn set(&mut self, section: CorrectionPaneTextSection, offset: usize) {
        match section {
            CorrectionPaneTextSection::Status => self.status = offset,
            CorrectionPaneTextSection::ProviderDetails => self.provider_details = offset,
            CorrectionPaneTextSection::ProviderOutput => self.provider_output = offset,
            CorrectionPaneTextSection::SavedText => self.saved_text = offset,
            CorrectionPaneTextSection::EffectiveText => self.effective_text = offset,
            CorrectionPaneTextSection::Draft => self.draft = offset,
            CorrectionPaneTextSection::ImePreview => self.ime_preview = offset,
        }
    }
}

fn append_pane_line(layout: &mut CorrectionPaneLayout, line: String) -> usize {
    let row = layout.lines.len();
    layout.lines.push(line);
    row
}

fn safe_pane_display_grapheme(grapheme: &str) -> String {
    if matches!(grapheme, "\n" | "\r\n" | "\r") {
        String::new()
    } else if grapheme.chars().any(char::is_control) {
        "�".to_owned()
    } else {
        grapheme.to_owned()
    }
}

fn grapheme_pixel_boundaries(text: &str, utf16_extents: &[i32]) -> Vec<i32> {
    let mut boundaries = Vec::with_capacity(text.graphemes(true).count().saturating_add(1));
    boundaries.push(0);
    let mut utf16_units = 0usize;
    for grapheme in text.graphemes(true) {
        utf16_units = utf16_units.saturating_add(grapheme.encode_utf16().count());
        let fallback = boundaries.last().copied().unwrap_or_default();
        let extent = utf16_extents
            .get(utf16_units.saturating_sub(1))
            .copied()
            .unwrap_or(fallback);
        boundaries.push(extent);
    }
    boundaries
}

fn measured_pane_text_rows(
    text: &str,
    maximum_width_px: i32,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<MeasuredPaneTextRow>> {
    let graphemes = text
        .graphemes(true)
        .map(safe_pane_display_grapheme)
        .collect::<Vec<_>>();
    let maximum_width_px = maximum_width_px.max(1);
    let mut rows = Vec::new();
    let mut logical_start = 0usize;

    loop {
        let logical_end = graphemes[logical_start..]
            .iter()
            .position(String::is_empty)
            .map_or(graphemes.len(), |relative| logical_start + relative);
        let logical_text = graphemes[logical_start..logical_end].concat();
        let logical_extents = measurements.advances(&logical_text)?;
        let logical_boundaries = grapheme_pixel_boundaries(&logical_text, &logical_extents);
        let logical_len = logical_end.saturating_sub(logical_start);

        if logical_len == 0 {
            rows.push(MeasuredPaneTextRow {
                text: String::new(),
                grapheme_range: logical_start..logical_start,
            });
        } else {
            let mut row_start = 0usize;
            while row_start < logical_len {
                let mut row_end = row_start;
                while row_end < logical_len {
                    let next = row_end + 1;
                    let width =
                        logical_boundaries[next].saturating_sub(logical_boundaries[row_start]);
                    if width > maximum_width_px && row_end > row_start {
                        break;
                    }
                    row_end = next;
                    if width > maximum_width_px {
                        break;
                    }
                }
                if row_end == row_start {
                    row_end = row_start + 1;
                }

                let mut row_text = logical_text_for_range(
                    &graphemes,
                    logical_start + row_start..logical_start + row_end,
                );
                let mut row_extents = measurements.advances(&row_text)?;
                let mut boundary_x = grapheme_pixel_boundaries(&row_text, &row_extents);
                while row_end > row_start + 1
                    && boundary_x.last().copied().unwrap_or_default() > maximum_width_px
                {
                    row_end -= 1;
                    row_text = logical_text_for_range(
                        &graphemes,
                        logical_start + row_start..logical_start + row_end,
                    );
                    row_extents = measurements.advances(&row_text)?;
                    boundary_x = grapheme_pixel_boundaries(&row_text, &row_extents);
                }
                rows.push(MeasuredPaneTextRow {
                    text: row_text,
                    grapheme_range: logical_start + row_start..logical_start + row_end,
                });
                row_start = row_end;
            }
        }

        if logical_end == graphemes.len() {
            break;
        }
        logical_start = logical_end + 1;
        if logical_start > graphemes.len() {
            break;
        }
    }
    Ok(rows)
}

fn logical_text_for_range(graphemes: &[String], range: Range<usize>) -> String {
    graphemes[range].concat()
}

fn scroll_view_range(total_rows: usize, visible_rows: usize, offset: usize) -> Range<usize> {
    let start = offset.min(total_rows.saturating_sub(visible_rows));
    start..start.saturating_add(visible_rows).min(total_rows)
}

fn append_scrolled_measured_rows(
    layout: &mut CorrectionPaneLayout,
    section: CorrectionPaneTextSection,
    rows: &[MeasuredPaneTextRow],
    visible_rows: usize,
    offset: usize,
) -> Range<usize> {
    let visible_range = scroll_view_range(rows.len(), visible_rows, offset);
    let row_start = layout.lines.len();
    for row in visible_range.clone() {
        append_pane_line(layout, rows[row].text.clone());
    }
    while layout.lines.len().saturating_sub(row_start) < visible_rows {
        append_pane_line(layout, String::new());
    }
    let row_range = row_start..layout.lines.len();
    layout.scroll_regions.push(CorrectionPaneScrollRegion {
        section,
        row_range: row_range.clone(),
        total_rows: rows.len(),
        visible_rows,
    });
    row_range
}

fn extent_at_utf16_boundary(extents: &[i32], utf16_boundary: usize) -> i32 {
    if utf16_boundary == 0 {
        0
    } else {
        extents
            .get(utf16_boundary - 1)
            .copied()
            .unwrap_or_else(|| extents.last().copied().unwrap_or_default())
    }
}

fn measured_editor_display_rows(
    editor: &CorrectionTextEditor,
    maximum_width_px: i32,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<MeasuredEditorDisplayRow>> {
    let marker_extents = measurements.advances("[]|")?;
    let marker_reserve = marker_extents.last().copied().unwrap_or(0).max(1);
    let text_rows = measured_pane_text_rows(
        editor.text(),
        maximum_width_px.saturating_sub(marker_reserve).max(1),
        measurements,
    )?;
    let graphemes = editor.text().graphemes(true).collect::<Vec<_>>();
    let selection = editor.selection_graphemes();
    let cursor = editor.cursor_grapheme();
    let mut output = Vec::with_capacity(text_rows.len());
    for (row_index, row) in text_rows.iter().enumerate() {
        let mut line = String::new();
        let mut boundary_units = Vec::with_capacity(row.grapheme_range.len().saturating_add(1));
        for (index, grapheme) in graphemes
            .iter()
            .enumerate()
            .take(row.grapheme_range.end)
            .skip(row.grapheme_range.start)
        {
            let is_wrapped_start = row_index > 0
                && text_rows[row_index - 1].grapheme_range.end == row.grapheme_range.start
                && index == row.grapheme_range.start;
            boundary_units.push(line.encode_utf16().count());
            if !is_wrapped_start {
                append_editor_caret_marker(&mut line, selection.as_ref(), cursor, index);
            }
            line.push_str(&safe_pane_display_grapheme(grapheme));
        }
        boundary_units.push(line.encode_utf16().count());
        append_editor_caret_marker(
            &mut line,
            selection.as_ref(),
            cursor,
            row.grapheme_range.end,
        );
        let line_extents = measurements.advances(&line)?;
        let boundary_x = boundary_units
            .into_iter()
            .map(|boundary| extent_at_utf16_boundary(&line_extents, boundary))
            .collect();
        output.push((line, row.grapheme_range.clone(), boundary_x));
    }
    Ok(output)
}

fn append_scrolled_editor_rows(
    layout: &mut CorrectionPaneLayout,
    rows: &[MeasuredEditorDisplayRow],
    visible_rows: usize,
    offset: usize,
) -> Range<usize> {
    let visible_range = scroll_view_range(rows.len(), visible_rows, offset);
    let row_start = layout.lines.len();
    for row_index in visible_range {
        let (line, grapheme_range, boundary_x) = &rows[row_index];
        append_pane_line(layout, line.clone());
        layout.editor_grapheme_ranges.push(grapheme_range.clone());
        layout.editor_row_hit_offsets.push(boundary_x.clone());
    }
    while layout.lines.len().saturating_sub(row_start) < visible_rows {
        append_pane_line(layout, String::new());
        layout.editor_grapheme_ranges.push(0..0);
        layout.editor_row_hit_offsets.push(vec![0]);
    }
    let row_range = row_start..layout.lines.len();
    layout.editor_rows = Some(row_range.clone());
    layout.scroll_regions.push(CorrectionPaneScrollRegion {
        section: CorrectionPaneTextSection::Draft,
        row_range: row_range.clone(),
        total_rows: rows.len(),
        visible_rows,
    });
    row_range
}

fn inline_editor_cursor_at(
    layout: &CorrectionPaneLayout,
    field: InlineEditorField,
    row: usize,
    x_px: i32,
) -> Option<usize> {
    let inline = layout
        .inline_editor_rows
        .iter()
        .find(|inline| inline.field == field && inline.row_index == row)?;
    Some(
        inline
            .visible_graphemes
            .start
            .saturating_add(nearest_grapheme_boundary(&inline.boundary_x, x_px)),
    )
}

fn pane_text_width(text: &str, measurements: &mut GdiTextAdvanceCache) -> io::Result<i32> {
    measurements
        .advances(text)
        .map(|advances| advances.last().copied().unwrap_or_default())
}

fn correction_action_hit_targets(
    label: &str,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<(Range<i32>, CorrectionPaneAction)>> {
    let labels = [
        ("[Convert]", CorrectionPaneAction::Convert),
        ("[Save]", CorrectionPaneAction::Save),
        ("[Reset]", CorrectionPaneAction::Reset),
        ("[Cancel]", CorrectionPaneAction::Cancel),
        ("[Copy]", CorrectionPaneAction::Copy),
        ("[Export]", CorrectionPaneAction::Export),
    ];
    measured_action_hit_targets(label, &labels, measurements)
}

fn read_only_correction_action_hit_targets(
    label: &str,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<(Range<i32>, CorrectionPaneAction)>> {
    let labels = [
        ("[Copy]", CorrectionPaneAction::Copy),
        ("[Export]", CorrectionPaneAction::Export),
    ];
    measured_action_hit_targets(label, &labels, measurements)
}

fn project_action_hit_targets(
    label: &str,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<(Range<i32>, CorrectionPaneAction)>> {
    let labels = [
        ("[New]", CorrectionPaneAction::NewProject),
        ("[Open]", CorrectionPaneAction::OpenProject),
    ];
    measured_action_hit_targets(label, &labels, measurements)
}

fn correction_format_hit_targets(
    label: &str,
    formats: export::ExportFormats,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<(Range<i32>, CorrectionPaneAction)>> {
    let labels = [
        (
            export::ExportFormat::Markdown.ui_label(formats.markdown),
            CorrectionPaneAction::ToggleMarkdown,
        ),
        (
            export::ExportFormat::Html.ui_label(formats.html),
            CorrectionPaneAction::ToggleHtml,
        ),
        (
            export::ExportFormat::Docx.ui_label(formats.docx),
            CorrectionPaneAction::ToggleDocx,
        ),
        (
            export::ExportFormat::Pdf.ui_label(formats.pdf),
            CorrectionPaneAction::TogglePdf,
        ),
    ];
    measured_action_hit_targets(label, &labels, measurements)
}

fn measured_action_hit_targets(
    label: &str,
    labels: &[(&str, CorrectionPaneAction)],
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<Vec<(Range<i32>, CorrectionPaneAction)>> {
    let advances = measurements.advances(label)?;
    let boundaries = grapheme_pixel_boundaries(label, &advances);
    let graphemes = label.graphemes(true).collect::<Vec<_>>();
    let mut cursor = 0usize;
    let mut targets = Vec::with_capacity(labels.len());
    for (index, (button, action)) in labels.iter().enumerate() {
        let start = cursor;
        let end = start.saturating_add(button.graphemes(true).count());
        if end > graphemes.len() || end >= boundaries.len() {
            return Ok(Vec::new());
        }
        let hit_end = if index + 1 < labels.len() && graphemes.get(end) == Some(&" ") {
            end + 1
        } else {
            end
        };
        targets.push((boundaries[start]..boundaries[hit_end], *action));
        cursor = hit_end;
    }
    Ok(targets)
}

fn should_process_winit_mouse_input(
    capture_mode: CaptureMode,
    origin: MouseMessageOrigin,
    has_active_canvas_pointer: bool,
    has_pending_direct_action: bool,
    targets_pane_action: bool,
) -> bool {
    // Unknown origin must remain a usable mouse event; only a confirmed pen
    // promotion that overlaps Direct-owned input or a pane action is filtered.
    capture_mode != CaptureMode::DirectWmPointer
        || (match origin {
            MouseMessageOrigin::PenPromoted { .. } => {
                !has_active_canvas_pointer && !has_pending_direct_action && !targets_pane_action
            }
            MouseMessageOrigin::TouchPromoted { .. } | MouseMessageOrigin::Unknown => true,
        })
}

fn modal_mouse_input_is_owned(
    owners: &DirectUiPointerOwnerTracker,
    origin: MouseMessageOrigin,
) -> bool {
    match origin {
        MouseMessageOrigin::PenPromoted { cursor_id }
        | MouseMessageOrigin::TouchPromoted { cursor_id } => owners.has_modal_pointer_id(cursor_id),
        MouseMessageOrigin::Unknown => false,
    }
}

fn move_text_editor_cursor(editor: &mut CorrectionTextEditor, right: bool, extend: bool) {
    match (right, extend) {
        (true, true) => editor.move_cursor_right_extending_selection(),
        (false, true) => editor.move_cursor_left_extending_selection(),
        (true, false) => editor.move_cursor_right(),
        (false, false) => editor.move_cursor_left(),
    }
}

fn append_editor_caret_marker(
    line: &mut String,
    selection: Option<&Range<usize>>,
    cursor: usize,
    index: usize,
) {
    if let Some(selection) = selection {
        if selection.start == index {
            line.push('[');
        }
        if selection.end == index {
            line.push(']');
        }
    } else if cursor == index {
        line.push('|');
    }
}

fn inline_text_editor_line(
    prefix: &str,
    editor: &CorrectionTextEditor,
    field: InlineEditorField,
    maximum_width_px: i32,
    measurements: &mut GdiTextAdvanceCache,
) -> io::Result<(String, InlineEditorRowLayout)> {
    let text = editor
        .preview_text()
        .unwrap_or_else(|_| "invalid draft".to_owned());
    let graphemes = text
        .graphemes(true)
        .map(|grapheme| match grapheme {
            "\n" | "\r\n" | "\r" => "↵".to_owned(),
            _ if grapheme.chars().any(char::is_control) => "�".to_owned(),
            _ => grapheme.to_owned(),
        })
        .collect::<Vec<_>>();
    let selection = editor.selection_graphemes();
    let cursor = editor.cursor_grapheme().min(graphemes.len());
    let prefix_width = pane_text_width(prefix, measurements)?;
    let marker_reserve = pane_text_width("[]|", measurements)?.max(1);
    let ellipsis_width = pane_text_width("…", measurements)?;
    let capacity = maximum_width_px
        .saturating_sub(prefix_width)
        .saturating_sub(marker_reserve)
        .saturating_sub(ellipsis_width.saturating_mul(2))
        .max(1);
    let display_text = graphemes.concat();
    let display_extents = measurements.advances(&display_text)?;
    let display_boundaries = grapheme_pixel_boundaries(&display_text, &display_extents);
    let mut start = cursor;
    let before_capacity = capacity / 2;
    while start > 0
        && display_boundaries[cursor].saturating_sub(display_boundaries[start - 1])
            <= before_capacity
    {
        start -= 1;
    }
    let mut end = cursor;
    while end < graphemes.len()
        && display_boundaries[end + 1].saturating_sub(display_boundaries[start]) <= capacity
    {
        end += 1;
    }
    if end == start && end < graphemes.len() {
        end += 1;
    }

    let mut line = String::with_capacity(prefix.len().saturating_add(text.len()).saturating_add(8));
    let mut boundary_units = Vec::with_capacity(end.saturating_sub(start).saturating_add(1));
    line.push_str(prefix);
    if start > 0 {
        line.push('…');
    }
    for (index, grapheme) in graphemes.iter().enumerate().take(end).skip(start) {
        boundary_units.push(line.encode_utf16().count());
        if let Some(selection) = &selection {
            if selection.start == index {
                line.push('[');
            }
            if selection.end == index {
                line.push(']');
            }
        } else if cursor == index {
            line.push('|');
        }
        line.push_str(grapheme);
    }
    boundary_units.push(line.encode_utf16().count());
    if let Some(selection) = &selection {
        if selection.start == end {
            line.push('[');
        }
        if selection.end == end {
            line.push(']');
        }
    } else if cursor == end {
        line.push('|');
    }
    if end < graphemes.len() {
        line.push('…');
    }
    let line_extents = measurements.advances(&line)?;
    let boundary_x = boundary_units
        .into_iter()
        .map(|boundary| extent_at_utf16_boundary(&line_extents, boundary))
        .collect();
    Ok((
        line,
        InlineEditorRowLayout {
            field,
            row_index: 0,
            visible_graphemes: start..end,
            boundary_x,
        },
    ))
}

fn direct_screen_point_in_correction_pane(
    screen_point: (i32, i32),
    client_origin: CanvasOrigin,
    client_size: (u32, u32),
) -> bool {
    let client_x = i64::from(screen_point.0) - client_origin.x_screen_px;
    let client_y = i64::from(screen_point.1) - client_origin.y_screen_px;
    let width = i64::from(client_size.0);
    let height = i64::from(client_size.1);
    correction_pane_contains_client_point(client_x, client_y, width, height)
}

fn correction_pane_left_edge(client_width: i64) -> i64 {
    client_width
        .saturating_sub(i64::from(CORRECTION_PANE_WIDTH_PX))
        .max(0)
}

fn correction_pane_left_edge_i32(client_width: i32) -> i32 {
    i32::try_from(correction_pane_left_edge(i64::from(client_width))).unwrap_or(0)
}

fn correction_pane_contains_client_point(
    client_x: i64,
    client_y: i64,
    client_width: i64,
    client_height: i64,
) -> bool {
    client_width > 0
        && client_height > 0
        && client_x >= correction_pane_left_edge(client_width)
        && client_x < client_width
        && client_y >= 0
        && client_y < client_height
}

fn direct_pen_screen_point(batch: &win32_pointer::DirectPenHistoryBatch) -> Option<(i32, i32)> {
    let first = batch.samples.first()?;
    let device_handle = first.source_device_handle_raw_session_scoped;
    if batch
        .samples
        .iter()
        .any(|sample| sample.source_device_handle_raw_session_scoped != device_handle)
    {
        return None;
    }
    let mut pen_samples = batch.samples.iter().filter(|sample| {
        sample.pointer_type_raw == windows_sys::Win32::UI::WindowsAndMessaging::PT_PEN
            && sample.attribution == win32_pointer::PointerAttribution::MatchesRequestedPointer
            && sample.pointer_id_raw == batch.pointer_id_requested
            && sample.source_device_handle_raw_session_scoped == device_handle
    });
    let sample = if batch.message_kind == PointerMessageKind::Up {
        pen_samples.next_back()?
    } else {
        pen_samples.next()?
    };
    Some((
        sample.position.pt_pixel_location_raw.x,
        sample.position.pt_pixel_location_raw.y,
    ))
}

fn direct_pen_ui_screen_point(batch: &win32_pointer::DirectPenHistoryBatch) -> Option<(i32, i32)> {
    let first = batch.samples.first()?;
    let device_handle = first.source_device_handle_raw_session_scoped;
    if batch
        .samples
        .iter()
        .any(|sample| sample.source_device_handle_raw_session_scoped != device_handle)
    {
        return None;
    }
    let sample = batch.samples.iter().find(|sample| {
        sample.pointer_type_raw == windows_sys::Win32::UI::WindowsAndMessaging::PT_PEN
            && sample.source_device_handle_raw_session_scoped == device_handle
    })?;
    Some((
        sample.position.pt_pixel_location_raw.x,
        sample.position.pt_pixel_location_raw.y,
    ))
}

fn direct_pen_down_starts_in_correction_pane(
    batch: &win32_pointer::DirectPenHistoryBatch,
    client_origin: Option<CanvasOrigin>,
    client_size: Option<(u32, u32)>,
) -> bool {
    if batch.message_kind != PointerMessageKind::Down {
        return false;
    }
    let (Some(origin), Some(size), Some(screen_point)) = (
        client_origin,
        client_size,
        direct_pen_ui_screen_point(batch),
    ) else {
        return false;
    };
    direct_screen_point_in_correction_pane(screen_point, origin, size)
}

fn correction_pane_action_at_client_layout(
    x: i32,
    y: i32,
    client_size: (u32, u32),
    layout: &CorrectionPaneLayout,
) -> Option<CorrectionPaneAction> {
    let width = i32::try_from(client_size.0).unwrap_or(i32::MAX);
    let height = i32::try_from(client_size.1).unwrap_or(i32::MAX);
    if !correction_pane_contains_client_point(
        i64::from(x),
        i64::from(y),
        i64::from(width),
        i64::from(height),
    ) {
        return None;
    }
    let pane_left = correction_pane_left_edge_i32(width);
    let row = usize::try_from(
        y.saturating_sub(CORRECTION_PANE_PADDING_PX) / CORRECTION_PANE_ROW_HEIGHT_PX,
    )
    .ok()?;
    if layout.action_row == Some(row) || layout.format_row == Some(row) {
        let action_offset = x
            .saturating_sub(pane_left)
            .saturating_sub(CORRECTION_PANE_PADDING_PX);
        let targets = if layout.action_row == Some(row) {
            &layout.action_hit_targets
        } else {
            &layout.format_hit_targets
        };
        return targets
            .iter()
            .find(|(target, _)| target.contains(&action_offset))
            .map(|(_, action)| *action);
    }
    if layout.project_action_row == Some(row) {
        let action_offset = x
            .saturating_sub(pane_left)
            .saturating_sub(CORRECTION_PANE_PADDING_PX);
        return layout
            .project_action_hit_targets
            .iter()
            .find(|(target, _)| target.contains(&action_offset))
            .map(|(_, action)| *action);
    }
    if layout.load_config_row == Some(row) {
        return Some(CorrectionPaneAction::LoadProviderConfig);
    }
    None
}

fn correction_pane_action_at_screen_layout(
    screen_point: (i32, i32),
    client_origin: Option<CanvasOrigin>,
    client_size: Option<(u32, u32)>,
    layout: Option<&CorrectionPaneLayout>,
) -> Option<CorrectionPaneAction> {
    let (origin, client_size, layout) = (client_origin?, client_size?, layout?);
    let x = i64::from(screen_point.0).checked_sub(origin.x_screen_px)?;
    let y = i64::from(screen_point.1).checked_sub(origin.y_screen_px)?;
    correction_pane_action_at_client_layout(
        i32::try_from(x).ok()?,
        i32::try_from(y).ok()?,
        client_size,
        layout,
    )
}

fn route_direct_batch_to_correction_ui(
    owners: &mut DirectUiPointerOwnerTracker,
    batch: &win32_pointer::DirectPenHistoryBatch,
    client_origin: Option<CanvasOrigin>,
    client_size: Option<(u32, u32)>,
    pane_layout: Option<&CorrectionPaneLayout>,
) -> (DirectUiPointerRoute, Option<CorrectionPaneAction>) {
    match batch.message_kind {
        PointerMessageKind::Down => {
            let Some(first) = batch.samples.first() else {
                return (DirectUiPointerRoute::Canvas, None);
            };
            let starts_in_ui =
                direct_pen_down_starts_in_correction_pane(batch, client_origin, client_size);
            let action = direct_pen_screen_point(batch).and_then(|point| {
                correction_pane_action_at_screen_layout(
                    point,
                    client_origin,
                    client_size,
                    pane_layout,
                )
            });
            (
                owners.route_down(
                    (
                        first.source_device_handle_raw_session_scoped,
                        batch.pointer_id_requested,
                    ),
                    starts_in_ui,
                    action,
                ),
                None,
            )
        }
        PointerMessageKind::Update | PointerMessageKind::Up => {
            let Some(first) = batch.samples.first() else {
                if batch.message_kind == PointerMessageKind::Up {
                    return (owners.release_pointer_id(batch.pointer_id_requested), None);
                }
                return (DirectUiPointerRoute::Canvas, None);
            };
            let action_at_release = if batch.message_kind == PointerMessageKind::Up {
                direct_pen_screen_point(batch).and_then(|point| {
                    correction_pane_action_at_screen_layout(
                        point,
                        client_origin,
                        client_size,
                        pane_layout,
                    )
                })
            } else {
                None
            };
            owners.route_continuation(
                (
                    first.source_device_handle_raw_session_scoped,
                    batch.pointer_id_requested,
                ),
                batch.message_kind,
                action_at_release,
            )
        }
    }
}

fn nearest_grapheme_boundary(boundary_x: &[i32], x_px: i32) -> usize {
    if boundary_x.len() <= 1 {
        return 0;
    }
    boundary_x
        .windows(2)
        .position(|pair| x_px < pair[0].saturating_add(pair[1].saturating_sub(pair[0]) / 2))
        .unwrap_or(boundary_x.len() - 1)
}

fn correction_pane_scroll_offset(current: usize, wheel_rows: f64, maximum: usize) -> usize {
    let current = current.min(maximum);
    if !wheel_rows.is_finite() || wheel_rows == 0.0 {
        return current;
    }
    let rows = wheel_rows.abs().ceil().max(1.0) as usize;
    if wheel_rows > 0.0 {
        current.saturating_sub(rows)
    } else {
        current.saturating_add(rows).min(maximum)
    }
}

fn correction_editor_scroll_offset_for_caret(
    current: usize,
    caret_row: usize,
    total_rows: usize,
    visible_rows: usize,
) -> usize {
    let maximum = total_rows.saturating_sub(visible_rows);
    let current = current.min(maximum);
    if caret_row < current {
        caret_row.min(maximum)
    } else if caret_row >= current.saturating_add(visible_rows) {
        caret_row
            .saturating_add(1)
            .saturating_sub(visible_rows)
            .min(maximum)
    } else {
        current
    }
}

#[cfg(test)]
fn correction_pane_visible_row_count(client_height: u32) -> usize {
    let height = i32::try_from(client_height).unwrap_or(i32::MAX);
    usize::try_from(
        (height - 2 * CORRECTION_PANE_PADDING_PX).max(0) / CORRECTION_PANE_ROW_HEIGHT_PX,
    )
    .unwrap_or_default()
}

fn is_control_alt_shortcut(control: bool, alt: bool, alt_graph: bool) -> bool {
    control && alt && !alt_graph
}

fn allows_keyboard_text(control: bool, alt: bool, alt_graph: bool) -> bool {
    alt_graph || (!control && !alt)
}

fn should_insert_keyboard_text(
    control: bool,
    alt: bool,
    alt_graph: bool,
    ime_preedit_active: bool,
    has_text: bool,
) -> bool {
    allows_keyboard_text(control, alt, alt_graph) && !ime_preedit_active && has_text
}

fn should_process_focused_text_key(state: ElementState, _repeat: bool) -> bool {
    // Repeated Windows KeyEvents can carry printable text and editing keys should repeat.
    state == ElementState::Pressed
}

fn focused_text_measurement_allows_input(
    focus: CorrectionPaneFocus,
    measurement_available: bool,
) -> bool {
    !focus.is_text_field() || measurement_available
}

fn convert_context_matches(
    pending: &PendingConvert,
    project_generation: u64,
    view_generation: u64,
    selected_strokes: Option<&[journal::StrokeRef]>,
    capture_pending_or_preview: bool,
) -> bool {
    pending.project_generation == project_generation
        && pending.view_generation == view_generation
        && !capture_pending_or_preview
        && selected_strokes == Some(pending.selected_strokes_in_ui_order.as_slice())
}

fn convert_phase_is_persisting(phase: &PendingConvertPhase) -> bool {
    matches!(phase, PendingConvertPhase::Persisting { .. })
}

fn convert_provider_failure_message(error: &ProviderErrorKind) -> &'static str {
    if matches!(error, ProviderErrorKind::TimedOut(_)) {
        "Convert provider timed out; no fallback was attempted"
    } else {
        "Convert provider failed; no fallback was attempted"
    }
}

#[cfg(test)]
fn safe_provider_error_code_for_test(error: &ProviderErrorKind) -> String {
    match error {
        ProviderErrorKind::InvalidConfiguration(_) => "invalid_configuration".to_owned(),
        ProviderErrorKind::InvalidRequest(_) => "invalid_request".to_owned(),
        ProviderErrorKind::InvalidResponse(_) => "invalid_response".to_owned(),
        ProviderErrorKind::ProtocolVersion { .. } => "protocol_version".to_owned(),
        ProviderErrorKind::OversizedFrame { .. } => "oversized_frame".to_owned(),
        ProviderErrorKind::TimedOut(provider_protocol::ProviderPhase::Handshake) => {
            "handshake_timed_out".to_owned()
        }
        ProviderErrorKind::TimedOut(provider_protocol::ProviderPhase::Recognition) => {
            "recognition_timed_out".to_owned()
        }
        ProviderErrorKind::TimedOut(provider_protocol::ProviderPhase::Shutdown) => {
            "shutdown_timed_out".to_owned()
        }
        ProviderErrorKind::Cancelled => "cancelled".to_owned(),
        ProviderErrorKind::SpawnFailed(_) => "spawn_failed".to_owned(),
        ProviderErrorKind::IoFailed { .. } => "io_failed".to_owned(),
        ProviderErrorKind::WorkerExited { .. } => "worker_exited".to_owned(),
        ProviderErrorKind::UnexpectedFrame(_) => "unexpected_frame".to_owned(),
        ProviderErrorKind::UnsupportedCapability(_) => "unsupported_capability".to_owned(),
        ProviderErrorKind::ProviderFailure { code, .. } => {
            let safe_code = !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
            format!(
                "provider_failure:{}",
                if safe_code {
                    code.as_str()
                } else {
                    "<redacted>"
                }
            )
        }
        ProviderErrorKind::StaleSourceRevision => "stale_source_revision".to_owned(),
        ProviderErrorKind::ProviderRequestMismatch => "provider_request_mismatch".to_owned(),
        ProviderErrorKind::ProviderConfigurationMismatch => {
            "provider_configuration_mismatch".to_owned()
        }
        ProviderErrorKind::WorkerThreadPanicked => "worker_thread_panicked".to_owned(),
        ProviderErrorKind::UnsupportedPlatform => "unsupported_platform".to_owned(),
        ProviderErrorKind::WorkerCapacityReached => "worker_capacity_reached".to_owned(),
        ProviderErrorKind::WorkerSubsystemPoisoned => "worker_subsystem_poisoned".to_owned(),
        ProviderErrorKind::ProcessCleanupFailed(_) => "process_cleanup_failed".to_owned(),
        ProviderErrorKind::AllocationFailed => "allocation_failed".to_owned(),
    }
}

#[derive(Debug, Default)]
struct ControlledStallTrigger {
    duration_ms: Option<u64>,
    armed: bool,
    triggered: bool,
}

#[derive(Debug, Default)]
struct PendingRecordCursor {
    next_index: usize,
}

fn cancel_mouse_canvas_gestures(
    cursor: &mut Option<(f64, f64)>,
    selection_drag_start: &mut Option<(f64, f64)>,
    move_drag_start: &mut Option<(f64, f64)>,
    pan_drag_last: &mut Option<(f64, f64)>,
) -> bool {
    let had_active_drag =
        selection_drag_start.is_some() || move_drag_start.is_some() || pan_drag_last.is_some();
    *cursor = None;
    *selection_drag_start = None;
    *move_drag_start = None;
    *pan_drag_last = None;
    had_active_drag
}

impl PendingRecordCursor {
    fn is_at_end(&self, pending_len: usize) -> bool {
        self.next_index == pending_len
    }

    fn take_new_range(&mut self, pending_len: usize) -> Range<usize> {
        if pending_len < self.next_index {
            self.next_index = 0;
        }
        let start = self.next_index;
        self.next_index = pending_len;
        start..pending_len
    }

    fn reset_after_buffer_clear(&mut self) {
        self.next_index = 0;
    }
}

fn modal_capture_fence_ready(
    cursor: &PendingRecordCursor,
    pending_records: usize,
    observation_sequences: usize,
    modal_ownership_tags: usize,
    has_deferred_batch: bool,
) -> bool {
    !has_deferred_batch
        && pending_records == observation_sequences
        && pending_records == modal_ownership_tags
        && cursor.is_at_end(pending_records)
}

fn close_resolution_transition_ready(
    cursor: &PendingRecordCursor,
    pending_records: usize,
    observation_sequences: usize,
    modal_ownership_tags: usize,
    has_deferred_batch: bool,
    has_active_contact: bool,
) -> bool {
    !has_active_contact
        && modal_capture_fence_ready(
            cursor,
            pending_records,
            observation_sequences,
            modal_ownership_tags,
            has_deferred_batch,
        )
}

fn close_prompt_mode(observer_poisoned: bool) -> ClosePromptMode {
    if observer_poisoned {
        ClosePromptMode::PoisonedCloseRecovery
    } else {
        ClosePromptMode::GuardedOwnedModal
    }
}

fn poisoned_close_prompt_ready(
    observer_poisoned: bool,
    owned_dialog_open: bool,
    has_deferred_capture: bool,
    has_pending_correction: bool,
) -> bool {
    observer_poisoned && !owned_dialog_open && !has_deferred_capture && !has_pending_correction
}

fn resolve_poisoned_close_choice(
    choice: project_dialog::CloseChoice,
    has_dirty_correction: bool,
    has_ime_preedit: bool,
) -> CloseChoiceResolution {
    resolve_close_choice(choice, has_dirty_correction, has_ime_preedit)
}

fn modal_canonical_capture_permitted(owned_dialog_open: bool) -> bool {
    !owned_dialog_open
}

fn modal_window_event_is_observable(owned_dialog_open: bool, event: &WindowEvent) -> bool {
    !owned_dialog_open || matches!(event, WindowEvent::Focused(_))
}

fn modal_probe_fence_is_owned(state: &ProbeState, fence: &ModalObservationFence) -> bool {
    if fence.end_sequence_exclusive < fence.start_sequence
        || fence.start_record_index > state.pending_records().len()
        || state.pending_records().len() != state.pending_record_observation_sequences().len()
        || state.pending_records().len() != state.pending_record_modal_ownership().len()
    {
        return false;
    }
    state.pending_record_observation_sequences()[fence.start_record_index..]
        .iter()
        .zip(state.pending_record_modal_ownership()[fence.start_record_index..].iter())
        .take_while(|(sequence, _)| **sequence < fence.end_sequence_exclusive)
        .all(|(sequence, modal_owned)| *sequence >= fence.start_sequence && *modal_owned)
        && !fence.overflowed
}

struct OwnedModalFlagGuard<'a>(&'a mut bool);

impl<'a> OwnedModalFlagGuard<'a> {
    fn enter(owned_dialog_open: &'a mut bool) -> Result<Self, OwnedModalError> {
        if *owned_dialog_open {
            return Err(OwnedModalError::AlreadyOpen);
        }
        *owned_dialog_open = true;
        Ok(Self(owned_dialog_open))
    }
}

impl Drop for OwnedModalFlagGuard<'_> {
    fn drop(&mut self) {
        *self.0 = false;
    }
}

fn with_owned_modal_flag<T>(
    owned_dialog_open: &mut bool,
    operation: impl FnOnce() -> T,
) -> Result<T, OwnedModalError> {
    let reset = OwnedModalFlagGuard::enter(owned_dialog_open)?;
    let result = operation();
    drop(reset);
    Ok(result)
}

impl ControlledStallTrigger {
    fn new(duration_ms: Option<u64>) -> Self {
        Self {
            duration_ms,
            armed: false,
            triggered: false,
        }
    }

    fn observe_operator_key(
        &mut self,
        physical_key: &PhysicalKey,
        state: ElementState,
        repeat: bool,
    ) -> bool {
        if self.duration_ms.is_some()
            && !self.triggered
            && !repeat
            && state == ElementState::Pressed
            && *physical_key == PhysicalKey::Code(KeyCode::F9)
        {
            self.armed = true;
            true
        } else {
            false
        }
    }

    fn take_armed_once(&mut self) -> Option<u64> {
        if self.armed && !self.triggered {
            self.armed = false;
            self.triggered = true;
            self.duration_ms
        } else {
            None
        }
    }
}

impl ProbeApp {
    fn modal_observer_is_permanently_poisoned(&self) -> bool {
        #[cfg(test)]
        if self.injected_modal_observer_poison {
            return true;
        }
        win32_pointer::modal_observer_is_poisoned()
    }

    fn defer_owned_modal_request(&mut self, request: DeferredOwnedModalRequest) {
        if self.deferred_owned_modal_request.is_none() {
            self.deferred_owned_modal_request = Some(request);
        }
    }

    fn with_owned_modal<T>(
        &mut self,
        operation: impl FnOnce(windows_sys::Win32::Foundation::HWND) -> T,
    ) -> Result<T, OwnedModalError> {
        self.with_owned_modal_mode(operation, false)
    }

    fn with_capacity_recovery_owned_modal<T>(
        &mut self,
        operation: impl FnOnce(windows_sys::Win32::Foundation::HWND) -> T,
    ) -> Result<T, OwnedModalError> {
        self.with_owned_modal_mode(operation, true)
    }

    fn with_owned_modal_mode<T>(
        &mut self,
        operation: impl FnOnce(windows_sys::Win32::Foundation::HWND) -> T,
        allow_stopped_direct_input: bool,
    ) -> Result<T, OwnedModalError> {
        let _allow_stopped_direct_input = self.owned_modal_preflight(allow_stopped_direct_input)?;
        let owner = self
            .window
            .as_ref()
            .and_then(raw_window_hwnd)
            .unwrap_or_default() as windows_sys::Win32::Foundation::HWND;
        let existing_quarantine = self
            .direct_ui_pointer_owners
            .modal_pointer_quarantine_snapshot()
            .ok_or(OwnedModalError::ObservationUnavailable)?;
        let observation_sequence = self.probe_state.borrow().observation_sequence_handle();
        let mut native_observer = ModalNativeObserver::start(
            owner,
            self.focused,
            &existing_quarantine,
            observation_sequence,
        )
        .map_err(|error| match error {
            ModalNativeObserverError::PendingInput | ModalNativeObserverError::AlreadyActive => {
                OwnedModalError::PendingCapture
            }
            ModalNativeObserverError::OwnerNotFocused => OwnedModalError::ActiveInteraction,
            ModalNativeObserverError::InvalidOwner
            | ModalNativeObserverError::WrongThread
            | ModalNativeObserverError::HookUnavailable
            | ModalNativeObserverError::ObserverOverflow => OwnedModalError::ObservationUnavailable,
        })?;
        if !native_observer.preflight_queue_is_clear() {
            return Err(OwnedModalError::PendingCapture);
        }
        native_observer
            .begin_dialog()
            .map_err(|_| OwnedModalError::PendingCapture)?;
        let start_sequence = self
            .probe_state
            .borrow_mut()
            .begin_modal_observation()
            .ok_or(OwnedModalError::ObservationUnavailable)?;
        let modal_guard = OwnedModalFlagGuard::enter(&mut self.owned_dialog_open)?;
        let operation_result = operation(owner);
        drop(modal_guard);
        let fence = self.probe_state.borrow_mut().end_modal_observation();
        let Some(fence) = fence else {
            self.mark_project_incomplete(
                "the pen input order could not be verified; project capture stopped safely"
                    .to_owned(),
            );
            return Err(OwnedModalError::OwnershipBoundaryFailed);
        };
        let sequence_range_valid = fence.start_sequence == start_sequence;
        let records_are_owned = {
            let state = self.probe_state.borrow();
            modal_probe_fence_is_owned(&state, &fence)
        };
        if !sequence_range_valid || !records_are_owned {
            self.mark_project_incomplete(
                "pen input could not be matched to its owner; project capture stopped safely"
                    .to_owned(),
            );
            return Err(OwnedModalError::OwnershipBoundaryFailed);
        }
        let (active_pointer_ids, quarantined_pointer_ids) = native_observer.pointer_snapshot();
        if !self
            .direct_ui_pointer_owners
            .reconcile_modal_pointer_ids(&active_pointer_ids, &quarantined_pointer_ids)
        {
            self.mark_project_incomplete(
                "the app could not track the current pen contact; project capture stopped safely"
                    .to_owned(),
            );
            return Err(OwnedModalError::OwnershipBoundaryFailed);
        }
        if native_observer.begin_draining().is_err() || native_observer.has_overflowed() {
            self.mark_project_incomplete(
                "the app could not finish checking queued pen input; project capture stopped safely"
                    .to_owned(),
            );
            return Err(OwnedModalError::OwnershipBoundaryFailed);
        }
        self.modal_native_observer = Some(native_observer);
        Ok(operation_result)
    }

    fn owned_modal_preflight(
        &self,
        allow_stopped_direct_input: bool,
    ) -> Result<bool, OwnedModalError> {
        if self.owned_dialog_open {
            return Err(OwnedModalError::AlreadyOpen);
        }
        let allow_stopped_direct_input = allow_stopped_direct_input
            && self.capture_mode == CaptureMode::DirectWmPointer
            && self.project_capacity_recovery.is_some()
            && !self.modal_observer_is_permanently_poisoned();
        let has_active_owner_contact = if allow_stopped_direct_input {
            self.direct_ui_pointer_owners
                .has_active_non_canvas_contact()
        } else {
            self.direct_ui_pointer_owners.has_active_contact()
        };
        if self.close_state != CloseState::Open
            || self.has_active_ime_preedit()
            || (self.direct_input_tracker.active_stroke_count() > 0 && !allow_stopped_direct_input)
            || self.canvas_tool_gesture_tracker.has_active_gesture()
            || has_active_owner_contact
            || self.canvas_selection_drag_start.is_some()
            || self.canvas_move_drag_start.is_some()
            || self.canvas_pan_drag_last.is_some()
        {
            return Err(OwnedModalError::ActiveInteraction);
        }
        if self.deferred_capture_batch.is_some() {
            return Err(OwnedModalError::PendingCapture);
        }
        if self.modal_native_observer.is_some() {
            return Err(OwnedModalError::PendingCapture);
        }
        {
            let state = self.probe_state.borrow();
            let pending_records = state.pending_records().len();
            let fence_ready = if allow_stopped_direct_input {
                self.deferred_capture_batch.is_none()
                    && pending_records == state.pending_record_observation_sequences().len()
                    && pending_records == state.pending_record_modal_ownership().len()
            } else {
                modal_capture_fence_ready(
                    &self.pending_record_cursor,
                    pending_records,
                    state.pending_record_observation_sequences().len(),
                    state.pending_record_modal_ownership().len(),
                    self.deferred_capture_batch.is_some(),
                )
            };
            if !fence_ready {
                return Err(OwnedModalError::PendingCapture);
            }
        }
        Ok(allow_stopped_direct_input)
    }

    fn show_owned_error(&mut self, title: &str, message: &str) {
        if let Err(error) =
            self.with_owned_modal(|owner| project_dialog::show_error(owner, title, message))
        {
            self.correction_panel_status = format!("{message} {}", error.status());
            if matches!(
                error,
                OwnedModalError::PendingCapture | OwnedModalError::ActiveInteraction
            ) {
                self.defer_owned_modal_request(DeferredOwnedModalRequest::Error {
                    title: title.to_owned(),
                    message: message.to_owned(),
                });
            }
        }
        self.request_redraw();
    }

    fn sync_modal_pointer_ownership(&mut self) -> bool {
        if self.modal_observer_is_permanently_poisoned() {
            self.mark_project_incomplete(
                "the native input ownership check failed; project capture was stopped safely"
                    .to_owned(),
            );
            self.modal_native_observer.take();
            return false;
        }
        let Some(observer) = self.modal_native_observer.as_ref() else {
            return true;
        };
        let (active_pointer_ids, quarantined_pointer_ids) = observer.pointer_snapshot();
        let overflowed = observer.has_overflowed();
        if overflowed
            || !self
                .direct_ui_pointer_owners
                .reconcile_modal_pointer_ids(&active_pointer_ids, &quarantined_pointer_ids)
        {
            self.mark_project_incomplete(
                "the app could not keep track of a pen contact; project capture stopped safely"
                    .to_owned(),
            );
            self.modal_native_observer.take();
            return false;
        }
        true
    }

    fn advance_modal_observer(&mut self) {
        if self.modal_native_observer.is_some() {
            if !self.sync_modal_pointer_ownership() {
                return;
            }
            let barrier_ready = self
                .modal_native_observer
                .as_mut()
                .is_some_and(ModalNativeObserver::poll_queue_barrier);
            if !barrier_ready {
                return;
            }
            self.modal_native_observer.take();
            if self.modal_observer_is_permanently_poisoned() {
                self.mark_project_incomplete(
                    "the native input hook could not be released safely; project capture was stopped"
                        .to_owned(),
                );
                return;
            }
        }
        self.advance_pending_close_choice_resolution();
    }

    fn retry_deferred_owned_modal_request(&mut self) {
        if self.modal_native_observer.is_some()
            || self.owned_dialog_open
            || self.pending_close_choice_resolution.is_some()
            || self.poisoned_close_prompt_pending
            || self.poisoned_close_recovery_active
            || self.modal_observer_is_permanently_poisoned()
        {
            return;
        }
        let Some(request) = self.deferred_owned_modal_request.take() else {
            return;
        };
        match request {
            DeferredOwnedModalRequest::ProjectDialog { open_existing } => {
                self.launch_project_window(open_existing);
            }
            DeferredOwnedModalRequest::CloseChoice => self.request_close(),
            DeferredOwnedModalRequest::Error { title, message } => {
                self.show_owned_error(&title, &message);
            }
        }
    }

    fn title(&self) -> String {
        let summary: ProbeSummary = self.probe_state.borrow().summary();
        let capture_state = capture_state(summary);
        let timing_state = timing_state(summary);
        let mode_label = match self.capture_mode {
            CaptureMode::DirectWmPointer => "mode direct WM_POINTER".to_owned(),
            CaptureMode::Wintab => format!("mode Wintab ({:?})", self.wintab.borrow().status()),
        };
        let latest_issue = summary
            .latest_incomplete_issue
            .map(|issue| format!("{issue:?}"))
            .unwrap_or_else(|| "none".to_owned());
        let latest_wintab_issue = self
            .wintab
            .borrow()
            .latest_issue()
            .or(summary.latest_wintab_issue);
        let latest_startup_issue = latest_startup_issue_label(summary);
        let validation_state = if summary.validation_anomaly_samples > 0 {
            "VALIDATION WARNING"
        } else {
            "validation clear"
        };
        let focus = match self.focused {
            Some(true) => "focused",
            Some(false) => "unfocused",
            None => "focus unknown",
        };
        let size = self
            .client_size
            .map(|(width, height)| format!("{width}x{height}"))
            .unwrap_or_else(|| "size unknown".to_owned());
        let diagnostics_status = self
            .diagnostics_status
            .as_ref()
            .map_or_else(String::new, |status| format!(" | {status}"));

        format!(
            "{STATUS} | {mode_label} | {capture_state} | {timing_state} | {validation_state} | startup issue {latest_startup_issue}{diagnostics_status} | records {} raw direct samples {} valid direct rows {} invalid candidates {} validation anomalies {} public events {} Wintab packets {} uncertain Wintab {} control notifications {} lifecycle {} issues {} | incomplete batches {} latest issue {} latest Wintab issue {:?} | omitted records {} batches {} samples {} | {focus} | client {size}",
            summary.records_retained,
            summary.samples,
            summary.valid_direct_pen_samples,
            summary.invalid_direct_pen_samples,
            summary.validation_anomaly_samples,
            summary.public_events,
            summary.wintab_packets,
            summary.uncertain_wintab_packets,
            summary.wintab_control_messages,
            summary.lifecycle_events,
            summary.issues,
            summary.incomplete_batches,
            latest_issue,
            latest_wintab_issue,
            summary.records_not_retained,
            summary.batches_not_retained,
            summary.samples_not_retained
        )
    }

    fn refresh_title(&mut self) {
        let now = Instant::now();
        if self
            .last_title_update
            .is_some_and(|last| now.duration_since(last) < TITLE_REFRESH_INTERVAL)
        {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        self.last_title_update = Some(now);
        let title = self.title();
        if self.last_title.as_deref() == Some(title.as_str()) {
            return;
        }
        window.set_title(&title);
        self.last_title = Some(title);
    }

    fn set_canvas_tool(&mut self, tool: CanvasTool) {
        if self.read_only_project.is_some() {
            if tool != CanvasTool::Select {
                self.canvas_status =
                    "Only selection is available in the verified read-only project view".to_owned();
                self.request_redraw();
                return;
            }
            self.canvas_tool_gesture_tracker.cancel_all();
            self.canvas_scene.set_tool(CanvasTool::Select);
            self.canvas_selection_drag_start = None;
            self.canvas_move_drag_start = None;
            self.canvas_scene.set_selection_rect(None);
            self.canvas_status = "Read-only selection; project ink is unchanged".to_owned();
            self.request_redraw();
            return;
        }
        if self.canvas_scene.tool() != tool {
            self.interrupt_active_canvas_strokes(StrokeInterruptionReason::CanvasToolChanged);
            self.canvas_tool_gesture_tracker.cancel_all();
        }
        self.canvas_scene.set_tool(tool);
        self.canvas_selection_drag_start = None;
        self.canvas_move_drag_start = None;
        self.canvas_scene.set_selection_rect(None);
        self.canvas_status = match tool {
            CanvasTool::Pen => {
                "Direct WM_POINTER pen input only (Windows Ink ON); public mouse events are not ink"
                    .to_owned()
            }
            CanvasTool::Eraser => {
                "Eraser: pen contact erases on native up; mouse click then Delete also works"
                    .to_owned()
            }
            CanvasTool::Select => {
                "Select: pen or mouse selects; drag a selected stroke to move".to_owned()
            }
        };
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn allocate_project_batch_id(&mut self) -> Option<u64> {
        let batch_id = self.next_project_batch_id;
        self.next_project_batch_id = batch_id.checked_add(1)?;
        Some(batch_id)
    }

    fn start_or_cancel_convert(&mut self) {
        #[cfg(test)]
        {
            self.last_provider_error_code = None;
        }
        if self.read_only_project.is_some() {
            self.canvas_status =
                "Convert is unavailable in the verified read-only project view".to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_convert.is_some() {
            self.cancel_convert("Convert canceled by the user".to_owned());
            return;
        }
        if self.local_convert_provider.is_none() {
            self.canvas_status =
                "Convert unavailable: supply an explicit --provider-config PATH; no provider is selected by default"
                    .to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_correction.is_some()
            || self
                .correction_session
                .as_ref()
                .is_some_and(CorrectionSession::is_dirty)
        {
            self.canvas_status =
                "Save or cancel the open correction draft before starting another Convert"
                    .to_owned();
            self.request_redraw();
            return;
        }
        if self.project_incomplete_reason.is_some()
            || self.deferred_capture_batch.is_some()
            || self.canvas_scene.has_preview_strokes()
            || self.canvas_selection_drag_start.is_some()
            || self.canvas_move_drag_start.is_some()
            || self.canvas_pan_drag_last.is_some()
        {
            self.canvas_status =
                "Convert unavailable while the project has pending or incomplete ink changes"
                    .to_owned();
            self.request_redraw();
            return;
        }
        let selected_strokes = match self.canvas_scene.selected_targets() {
            Ok(selected) if !selected.is_empty() => selected,
            Ok(_) => {
                self.canvas_status = "Select one region before Convert".to_owned();
                self.request_redraw();
                return;
            }
            Err(_) => {
                self.canvas_status = "Convert selection exceeds its fixed limits".to_owned();
                self.request_redraw();
                return;
            }
        };
        let generation = self.next_convert_generation;
        let Some(next_generation) = generation.checked_add(1) else {
            self.canvas_status = "Convert request identifier exhausted".to_owned();
            self.request_redraw();
            return;
        };
        self.next_convert_generation = next_generation;
        let Some(batch_id) = self.allocate_project_batch_id() else {
            self.canvas_status = "Convert queue identifier exhausted".to_owned();
            self.request_redraw();
            return;
        };
        let line_id = "line-1".to_owned();
        let mut pending = PendingConvert {
            generation,
            project_generation: self.project_generation,
            view_generation: self.convert_view_generation,
            cancelled: false,
            selected_strokes_in_ui_order: selected_strokes,
            line_id,
            request: None,
            ink_binding: None,
            generated_raster: None,
            phase: PendingConvertPhase::Transitioning,
        };
        let result = self
            .project_writer
            .as_mut()
            .map(|writer| writer.try_snapshot_for_convert(batch_id));
        match result {
            Some(Ok(())) => {
                pending.phase = PendingConvertPhase::SnapshotForPreparation { batch_id };
                self.pending_convert = Some(pending);
                self.canvas_status =
                    "Convert queued after accepted project writes; freezing the durable region"
                        .to_owned();
            }
            Some(Err(ProjectQueueError::QueueFull | ProjectQueueError::Backpressure { .. })) => {
                pending.phase = PendingConvertPhase::QueueSnapshotForPreparation { batch_id };
                self.pending_convert = Some(pending);
                self.canvas_status =
                    "Convert intent retained; waiting for project writer capacity".to_owned();
            }
            Some(Err(ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. }))
            | None => {
                self.canvas_status = "Convert unavailable: project writer stopped".to_owned();
            }
        }
        self.request_redraw();
    }

    fn cancel_convert(&mut self, message: String) {
        let Some(mut pending) = self.pending_convert.take() else {
            return;
        };
        if convert_phase_is_persisting(&pending.phase) {
            self.pending_convert = Some(pending);
            self.canvas_status =
                "Convert save is already queued; waiting for its durable result".to_owned();
            self.request_redraw();
            return;
        }
        if let PendingConvertPhase::Preparing { task, .. } = &mut pending.phase {
            task.cancel();
            pending.cancelled = true;
            self.pending_convert = Some(pending);
        } else {
            if self.close_state == CloseState::Open {
                if let Some(worker) = self.provider_worker.take() {
                    worker.cancel();
                }
            } else if let Some(worker) = self.provider_worker.as_ref() {
                worker.cancel();
            }
        }
        self.canvas_status = message;
        self.request_redraw();
    }

    fn note_convert_view_change(&mut self) {
        self.convert_view_generation = self.convert_view_generation.saturating_add(1);
        self.cancel_stale_export();
        if self.pending_convert.as_ref().is_some_and(|pending| {
            !matches!(&pending.phase, PendingConvertPhase::Persisting { .. })
        }) {
            self.cancel_convert(
                "Convert canceled because the selection or view changed".to_owned(),
            );
        }
    }

    fn export_context_is_current(&self, pending: &PendingExport) -> bool {
        let session = self.correction_session.as_ref();
        let selected_strokes = self.canvas_scene.selected_targets().ok();
        let read_only_context_matches = match &pending.source {
            PendingExportSource::ReadOnlyVerified { snapshot, .. } => self
                .read_only_project
                .as_ref()
                .is_some_and(|project| snapshot.matches_project(project)),
            PendingExportSource::Projection { .. } | PendingExportSource::InkOnly { .. } => {
                self.read_only_project.is_none()
            }
        };
        export_context_matches(
            pending,
            self.project_generation,
            self.convert_view_generation,
            session.map(|session| session.projection_id()),
            session.map(|session| &session.projection().ink),
            selected_strokes.as_deref(),
        ) && read_only_context_matches
    }

    fn cancel_stale_export(&self) {
        if let Some(pending) = self.pending_export.as_ref()
            && !self.export_context_is_current(pending)
        {
            pending.cancelled.store(true, Ordering::Release);
        }
    }

    fn convert_context_is_current(&self, pending: &PendingConvert) -> bool {
        let capture_pending_or_preview =
            self.deferred_capture_batch.is_some() || self.canvas_scene.has_preview_strokes();
        if capture_pending_or_preview {
            return convert_context_matches(
                pending,
                self.project_generation,
                self.convert_view_generation,
                None,
                true,
            );
        }
        let selected_strokes = self.canvas_scene.selected_targets().ok();
        convert_context_matches(
            pending,
            self.project_generation,
            self.convert_view_generation,
            selected_strokes.as_deref(),
            false,
        )
    }

    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn correction_pane_text_width_px(&self) -> i32 {
        let client_width = self
            .client_size
            .map_or(i64::from(CORRECTION_PANE_WIDTH_PX), |(width, _)| {
                i64::from(width)
            });
        let pane_width = client_width.min(i64::from(CORRECTION_PANE_WIDTH_PX)).max(0);
        i32::try_from(
            pane_width.saturating_sub(i64::from(CORRECTION_PANE_PADDING_PX.saturating_mul(2))),
        )
        .unwrap_or(1)
        .max(1)
    }

    fn refresh_pane_text_measurement_target(&mut self) -> io::Result<()> {
        let hwnd = match self.window.as_ref() {
            None => None,
            Some(window) => {
                let hwnd = raw_window_hwnd(window).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "pane text measurement could not resolve the live window HWND",
                    )
                })?;
                if hwnd == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "pane text measurement rejects a null live window HWND",
                    ));
                }
                Some(hwnd)
            }
        };
        self.pane_text_measurements.set_hwnd(hwnd);
        Ok(())
    }

    fn correction_pane_layout(&mut self) -> io::Result<CorrectionPaneLayout> {
        self.refresh_pane_text_measurement_target()?;
        let read_only = self.read_only_project.is_some();
        let text_width = self.correction_pane_text_width_px();
        let mut layout = CorrectionPaneLayout {
            lines: Vec::new(),
            editor_rows: None,
            editor_grapheme_ranges: Vec::new(),
            editor_row_hit_offsets: Vec::new(),
            action_row: None,
            action_hit_targets: Vec::new(),
            project_action_row: None,
            project_action_hit_targets: Vec::new(),
            format_row: None,
            format_hit_targets: Vec::new(),
            scroll_regions: Vec::new(),
            inline_editor_rows: Vec::new(),
            provider_path_row: None,
            provider_id_row: None,
            load_config_row: None,
            export_path_row: None,
        };
        append_pane_line(&mut layout, "RESULT / CORRECTION".to_owned());
        append_pane_line(&mut layout, "Wheel over text to scroll.".to_owned());
        let project_action_label = "[New] [Open]";
        let project_action_row = append_pane_line(&mut layout, project_action_label.to_owned());
        layout.project_action_row = Some(project_action_row);
        layout.project_action_hit_targets =
            project_action_hit_targets(project_action_label, &mut self.pane_text_measurements)?;
        let status_rows = measured_pane_text_rows(
            &self.correction_panel_status,
            text_width,
            &mut self.pane_text_measurements,
        )?;
        append_scrolled_measured_rows(
            &mut layout,
            CorrectionPaneTextSection::Status,
            &status_rows,
            2,
            self.correction_pane_scroll.status,
        );
        if let Some(session) = self.correction_session.as_ref() {
            let projection = session.projection();
            let candidate = session
                .candidates()
                .iter()
                .find(|candidate| candidate.rank == 0);
            let native_score = candidate
                .and_then(|candidate| candidate.native_score_raw.as_deref())
                .unwrap_or("unavailable");
            append_pane_line(&mut layout, "Provider details:".to_owned());
            let provider_details = format!(
                "Provider: {}\nProvider version: {}\nModel version: {}\nResource version: {}\nNative score: {} (uncalibrated)",
                projection.provider.provider_id,
                projection.provider.provider_version,
                projection
                    .provider
                    .model_version
                    .as_deref()
                    .unwrap_or("unavailable"),
                projection
                    .provider
                    .resource_version
                    .as_deref()
                    .unwrap_or("unavailable"),
                native_score,
            );
            let provider_detail_rows = measured_pane_text_rows(
                &provider_details,
                text_width,
                &mut self.pane_text_measurements,
            )?;
            append_scrolled_measured_rows(
                &mut layout,
                CorrectionPaneTextSection::ProviderDetails,
                &provider_detail_rows,
                4,
                self.correction_pane_scroll.provider_details,
            );
            append_pane_line(&mut layout, "Provider output (immutable):".to_owned());
            append_pane_line(&mut layout, "rank 0:".to_owned());
            let recognized_text = candidate.map_or("unavailable", |candidate| {
                candidate.recognized_text.as_str()
            });
            let wrapped = measured_pane_text_rows(
                recognized_text,
                text_width,
                &mut self.pane_text_measurements,
            )?;
            append_scrolled_measured_rows(
                &mut layout,
                CorrectionPaneTextSection::ProviderOutput,
                &wrapped,
                3,
                self.correction_pane_scroll.provider_output,
            );

            append_pane_line(
                &mut layout,
                format!(
                    "Corrections: {}; latest saved:",
                    session.correction_history().len()
                ),
            );
            let saved_text = match session.latest_saved_action() {
                Some(RegionCorrectionActionV1::SetText(text)) if text.is_empty() => {
                    "<empty>".to_owned()
                }
                Some(RegionCorrectionActionV1::SetText(text)) => text.clone(),
                Some(RegionCorrectionActionV1::Reset) => "Reset to provider output".to_owned(),
                None => "none".to_owned(),
            };
            let saved_rows =
                measured_pane_text_rows(&saved_text, text_width, &mut self.pane_text_measurements)?;
            append_scrolled_measured_rows(
                &mut layout,
                CorrectionPaneTextSection::SavedText,
                &saved_rows,
                2,
                self.correction_pane_scroll.saved_text,
            );
            append_pane_line(&mut layout, "Effective text:".to_owned());
            let effective = session.effective_text().unwrap_or("unavailable");
            let effective_rows =
                measured_pane_text_rows(effective, text_width, &mut self.pane_text_measurements)?;
            append_scrolled_measured_rows(
                &mut layout,
                CorrectionPaneTextSection::EffectiveText,
                &effective_rows,
                2,
                self.correction_pane_scroll.effective_text,
            );
            append_pane_line(
                &mut layout,
                if self.pending_correction.is_some() {
                    "Draft (save pending; editing paused):".to_owned()
                } else if read_only {
                    "Saved correction (read-only; Copy is available):".to_owned()
                } else {
                    "Draft (click to edit):".to_owned()
                },
            );
            let editor_rows = measured_editor_display_rows(
                session.editor(),
                text_width,
                &mut self.pane_text_measurements,
            )?;
            append_scrolled_editor_rows(
                &mut layout,
                &editor_rows,
                CORRECTION_PANE_MAX_EDITOR_ROWS,
                self.correction_pane_scroll.draft,
            );
            if session.editor().has_preedit()
                && let Ok(preview) = session.ime_preview_text()
            {
                append_pane_line(
                    &mut layout,
                    "IME composition preview (not saved):".to_owned(),
                );
                let preview_rows = measured_pane_text_rows(
                    &preview,
                    text_width,
                    &mut self.pane_text_measurements,
                )?;
                append_scrolled_measured_rows(
                    &mut layout,
                    CorrectionPaneTextSection::ImePreview,
                    &preview_rows,
                    2,
                    self.correction_pane_scroll.ime_preview,
                );
            }
        } else {
            append_pane_line(&mut layout, "No stored projection is open.".to_owned());
            append_pane_line(
                &mut layout,
                if read_only {
                    "Select committed ink to view, copy, or export; Convert is unavailable."
                        .to_owned()
                } else {
                    "Select committed ink and press F4 to convert.".to_owned()
                },
            );
            append_pane_line(
                &mut layout,
                "Provider output and corrections appear here.".to_owned(),
            );
        }
        append_pane_line(&mut layout, "Export formats: * selected".to_owned());
        let format_label = format!(
            "{} {} {} {}",
            export::ExportFormat::Markdown.ui_label(self.export_formats.markdown),
            export::ExportFormat::Html.ui_label(self.export_formats.html),
            export::ExportFormat::Docx.ui_label(self.export_formats.docx),
            export::ExportFormat::Pdf.ui_label(self.export_formats.pdf),
        );
        let format_row = append_pane_line(&mut layout, format_label.clone());
        layout.format_row = Some(format_row);
        layout.format_hit_targets = correction_format_hit_targets(
            &format_label,
            self.export_formats,
            &mut self.pane_text_measurements,
        )?;

        let action_label = if read_only {
            "[Copy] [Export]"
        } else {
            "[Convert] [Save] [Reset] [Cancel] [Copy] [Export]"
        };
        let action_row = append_pane_line(&mut layout, action_label.to_owned());
        layout.action_row = Some(action_row);
        layout.action_hit_targets = if read_only {
            read_only_correction_action_hit_targets(action_label, &mut self.pane_text_measurements)?
        } else {
            correction_action_hit_targets(action_label, &mut self.pane_text_measurements)?
        };

        if read_only {
            append_pane_line(
                &mut layout,
                "Provider setup is disabled in read-only mode.".to_owned(),
            );
        } else {
            append_pane_line(
                &mut layout,
                "Local provider setup (in memory only):".to_owned(),
            );
            let (provider_path_line, mut provider_path_layout) = inline_text_editor_line(
                "Config path: ",
                &self.provider_config_path_editor,
                InlineEditorField::ProviderConfigPath,
                text_width,
                &mut self.pane_text_measurements,
            )?;
            let provider_path_row = append_pane_line(&mut layout, provider_path_line);
            provider_path_layout.row_index = provider_path_row;
            layout.provider_path_row = Some(provider_path_row);
            layout.inline_editor_rows.push(provider_path_layout);
            let (provider_id_line, mut provider_id_layout) = inline_text_editor_line(
                "Provider ID: ",
                &self.provider_id_editor,
                InlineEditorField::ProviderId,
                text_width,
                &mut self.pane_text_measurements,
            )?;
            let provider_id_row = append_pane_line(&mut layout, provider_id_line);
            provider_id_layout.row_index = provider_id_row;
            layout.provider_id_row = Some(provider_id_row);
            layout.inline_editor_rows.push(provider_id_layout);
            layout.load_config_row = Some(append_pane_line(
                &mut layout,
                if self.local_convert_provider.is_some() {
                    "[Load config] loaded".to_owned()
                } else {
                    "[Load config] click to load".to_owned()
                },
            ));
        }
        let (export_path_line, mut export_path_layout) = inline_text_editor_line(
            "Export folder: ",
            &self.export_path_editor,
            InlineEditorField::ExportPath,
            text_width,
            &mut self.pane_text_measurements,
        )?;
        let export_path_row = append_pane_line(&mut layout, export_path_line);
        export_path_layout.row_index = export_path_row;
        layout.export_path_row = Some(export_path_row);
        layout.inline_editor_rows.push(export_path_layout);
        append_pane_line(
            &mut layout,
            "Export writes every selected format together; DOCX/PDF include the selected original ink.".to_owned(),
        );
        Ok(layout)
    }

    fn winit_mouse_input_targets_pane_action(
        &mut self,
        button: MouseButton,
        state: ElementState,
    ) -> bool {
        if button != MouseButton::Left || state != ElementState::Pressed {
            return false;
        }
        let (Some(cursor), Some((width, height))) = (self.canvas_cursor_client, self.client_size)
        else {
            return false;
        };
        let client_width = i32::try_from(width).unwrap_or(i32::MAX);
        let client_height = i32::try_from(height).unwrap_or(i32::MAX);
        let x = cursor.0.floor() as i32;
        let y = cursor.1.floor() as i32;
        if !correction_pane_contains_client_point(
            i64::from(x),
            i64::from(y),
            i64::from(client_width),
            i64::from(client_height),
        ) {
            return false;
        }
        let row = usize::try_from(
            y.saturating_sub(CORRECTION_PANE_PADDING_PX) / CORRECTION_PANE_ROW_HEIGHT_PX,
        )
        .unwrap_or(usize::MAX);
        match self.correction_pane_layout() {
            Ok(layout) => {
                layout.action_row == Some(row)
                    || layout.format_row == Some(row)
                    || layout.load_config_row == Some(row)
            }
            Err(_) => true,
        }
    }

    fn handle_correction_pane_wheel(&mut self, delta: &MouseScrollDelta) -> bool {
        let (Some(cursor), Some((width, height))) = (self.canvas_cursor_client, self.client_size)
        else {
            return false;
        };
        let client_width = i32::try_from(width).unwrap_or(i32::MAX);
        let client_height = i32::try_from(height).unwrap_or(i32::MAX);
        let x = cursor.0.floor() as i32;
        let y = cursor.1.floor() as i32;
        if !correction_pane_contains_client_point(
            i64::from(x),
            i64::from(y),
            i64::from(client_width),
            i64::from(client_height),
        ) {
            return false;
        }

        let row = usize::try_from(
            y.saturating_sub(CORRECTION_PANE_PADDING_PX) / CORRECTION_PANE_ROW_HEIGHT_PX,
        )
        .unwrap_or(usize::MAX);
        let layout = match self.correction_pane_layout() {
            Ok(layout) => layout,
            Err(_) => {
                self.correction_panel_status =
                    "Text measurement is unavailable; pane scrolling is paused.".to_owned();
                self.request_redraw();
                return true;
            }
        };
        let Some(region) = layout
            .scroll_regions
            .iter()
            .find(|region| region.row_range.contains(&row))
        else {
            return true;
        };
        let section = region.section;
        let total_rows = region.total_rows;
        let visible_rows = region.visible_rows;
        let wheel_rows = match delta {
            MouseScrollDelta::LineDelta(_, vertical) => f64::from(*vertical),
            MouseScrollDelta::PixelDelta(position) => {
                position.y / f64::from(CORRECTION_PANE_ROW_HEIGHT_PX)
            }
        };
        let maximum = total_rows.saturating_sub(visible_rows);
        let current = self.correction_pane_scroll.get(section);
        let mut next = correction_pane_scroll_offset(current, wheel_rows, maximum);
        if section == CorrectionPaneTextSection::Draft
            && self.correction_focus == CorrectionPaneFocus::CorrectionEditor
        {
            let Some(session) = self.correction_session.as_ref() else {
                return true;
            };
            let cursor = session.editor().cursor_grapheme();
            let rows = match measured_editor_display_rows(
                session.editor(),
                self.correction_pane_text_width_px(),
                &mut self.pane_text_measurements,
            ) {
                Ok(rows) => rows,
                Err(_) => {
                    self.correction_panel_status =
                        "Text measurement is unavailable; pane scrolling is paused.".to_owned();
                    self.request_redraw();
                    return true;
                }
            };
            let caret_row = rows
                .iter()
                .position(|(_, range, _)| cursor >= range.start && cursor <= range.end)
                .unwrap_or_else(|| rows.len().saturating_sub(1));
            if self.focused_ime_preedit_active() {
                let first_offset = caret_row.saturating_sub(visible_rows.saturating_sub(1));
                next = next.clamp(first_offset, caret_row.min(maximum));
            } else {
                let caret_visible =
                    caret_row >= next && caret_row < next.saturating_add(visible_rows);
                if !caret_visible {
                    self.correction_editor_browse_mode = true;
                    if let Some(window) = self.window.as_ref() {
                        window.set_ime_allowed(false);
                    }
                } else if self.correction_editor_browse_mode {
                    self.correction_editor_browse_mode = false;
                    if let Some(window) = self.window.as_ref() {
                        window.set_ime_allowed(true);
                    }
                }
            }
        }
        if next != current {
            self.correction_pane_scroll.set(section, next);
            self.request_redraw();
        }
        if section == CorrectionPaneTextSection::Draft
            && self.correction_focus == CorrectionPaneFocus::CorrectionEditor
            && !self.correction_editor_browse_mode
        {
            self.update_ime_cursor_area();
        }
        true
    }

    fn focused_text(&self) -> Option<&str> {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor => self
                .correction_session
                .as_ref()
                .map(|session| session.editor().text()),
            CorrectionPaneFocus::ProviderConfigPath => {
                Some(self.provider_config_path_editor.text())
            }
            CorrectionPaneFocus::ProviderId => Some(self.provider_id_editor.text()),
            CorrectionPaneFocus::ExportPath => Some(self.export_path_editor.text()),
            CorrectionPaneFocus::None => None,
        }
    }

    fn focused_selected_text(&self) -> Option<&str> {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor => self
                .correction_session
                .as_ref()
                .and_then(CorrectionSession::selected_text),
            CorrectionPaneFocus::ProviderConfigPath => {
                self.provider_config_path_editor.selected_text()
            }
            CorrectionPaneFocus::ProviderId => self.provider_id_editor.selected_text(),
            CorrectionPaneFocus::ExportPath => self.export_path_editor.selected_text(),
            CorrectionPaneFocus::None => None,
        }
    }

    fn focused_ime_preedit_active(&self) -> bool {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor => self
                .correction_session
                .as_ref()
                .is_some_and(|session| session.editor().has_preedit()),
            CorrectionPaneFocus::ProviderConfigPath => {
                self.provider_config_path_editor.has_preedit()
            }
            CorrectionPaneFocus::ProviderId => self.provider_id_editor.has_preedit(),
            CorrectionPaneFocus::ExportPath => self.export_path_editor.has_preedit(),
            CorrectionPaneFocus::None => false,
        }
    }

    fn provider_setup_fields_locked(&self) -> bool {
        self.pending_convert.is_some() || self.provider_worker.is_some()
    }

    fn set_correction_focus(&mut self, focus: CorrectionPaneFocus) -> bool {
        if self.read_only_project.is_some()
            && matches!(
                focus,
                CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
            )
        {
            self.correction_panel_status =
                "Provider setup is disabled in the verified read-only project view.".to_owned();
            self.request_redraw();
            return false;
        }
        if self.focused_ime_preedit_active() {
            self.correction_panel_status =
                "Finish or explicitly cancel the active IME composition before moving the text caret."
                    .to_owned();
            self.request_redraw();
            return false;
        }
        if focus != CorrectionPaneFocus::CorrectionEditor {
            self.correction_editor_browse_mode = false;
        }
        if focus == CorrectionPaneFocus::CorrectionEditor {
            if self.correction_session.is_none() {
                self.correction_panel_status = "There is no stored projection to edit.".to_owned();
                self.request_redraw();
                return false;
            }
            if self.pending_correction.is_some() {
                self.correction_panel_status =
                    "Editing is paused while the correction is saving.".to_owned();
                self.request_redraw();
                return false;
            }
            if self.read_only_project.is_none()
                && let Some(session) = self.correction_session.as_mut()
                && session.prepare_editor_for_edit().is_err()
            {
                self.correction_panel_status =
                    "The stored correction text could not be opened for editing.".to_owned();
                self.request_redraw();
                return false;
            }
        }
        self.correction_focus = focus;
        let has_window = self.window.is_some();
        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(
                focus.is_text_field()
                    && (self.read_only_project.is_none()
                        || focus == CorrectionPaneFocus::ExportPath),
            );
        }
        if has_window && focus.is_text_field() {
            self.update_ime_cursor_area();
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
        true
    }

    fn ensure_correction_editor_caret_visible(&mut self) -> io::Result<()> {
        if self.correction_focus != CorrectionPaneFocus::CorrectionEditor {
            return Ok(());
        }
        self.refresh_pane_text_measurement_target()?;
        let Some(session) = self.correction_session.as_ref() else {
            return Ok(());
        };
        let rows = measured_editor_display_rows(
            session.editor(),
            self.correction_pane_text_width_px(),
            &mut self.pane_text_measurements,
        )?;
        let cursor = session.editor().cursor_grapheme();
        let caret_row = rows
            .iter()
            .position(|(_, range, _)| cursor >= range.start && cursor <= range.end)
            .unwrap_or_else(|| rows.len().saturating_sub(1));
        self.correction_pane_scroll.draft = correction_editor_scroll_offset_for_caret(
            self.correction_pane_scroll.draft,
            caret_row,
            rows.len(),
            CORRECTION_PANE_MAX_EDITOR_ROWS,
        );
        if self.correction_editor_browse_mode {
            self.correction_editor_browse_mode = false;
            if let Some(window) = self.window.as_ref() {
                window.set_ime_allowed(self.read_only_project.is_none());
            }
        }
        Ok(())
    }

    fn ensure_focused_text_layout(&mut self) -> io::Result<()> {
        let focus = self.correction_focus;
        self.correction_pane_layout()?;
        if focus == CorrectionPaneFocus::CorrectionEditor {
            self.ensure_correction_editor_caret_visible()?;
        }
        Ok(())
    }

    fn prepare_focused_text_input(&mut self) -> bool {
        let measurement_available = self.ensure_focused_text_layout().is_ok();
        if focused_text_measurement_allows_input(self.correction_focus, measurement_available) {
            return true;
        }
        self.correction_panel_status =
            "Text measurement is unavailable; focused text input is paused.".to_owned();
        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(false);
        }
        self.request_redraw();
        false
    }

    fn update_ime_cursor_area(&mut self) {
        if self.read_only_project.is_some()
            && self.correction_focus != CorrectionPaneFocus::ExportPath
        {
            if let Some(window) = self.window.as_ref() {
                window.set_ime_allowed(false);
            }
            return;
        }
        if self.correction_focus == CorrectionPaneFocus::CorrectionEditor
            && self.correction_editor_browse_mode
        {
            return;
        }
        if self.correction_focus == CorrectionPaneFocus::CorrectionEditor
            && self.ensure_correction_editor_caret_visible().is_err()
        {
            if let Some(window) = self.window.as_ref() {
                window.set_ime_allowed(false);
            }
            return;
        }
        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(false);
        }
        let Some((width, _)) = self.client_size else {
            return;
        };
        let Ok(layout) = self.correction_pane_layout() else {
            return;
        };
        let (row, x_offset) = match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor => {
                let cursor = self
                    .correction_session
                    .as_ref()
                    .map_or(0, |session| session.editor().cursor_grapheme());
                let Some(editor_rows) = layout.editor_rows.as_ref() else {
                    return;
                };
                let row_index = layout
                    .editor_grapheme_ranges
                    .iter()
                    .position(|range| cursor >= range.start && cursor <= range.end);
                let Some(row_index) = row_index else {
                    return;
                };
                let range = &layout.editor_grapheme_ranges[row_index];
                let boundary = cursor
                    .saturating_sub(range.start)
                    .min(range.end.saturating_sub(range.start));
                let Some(x) = layout.editor_row_hit_offsets[row_index]
                    .get(boundary)
                    .copied()
                else {
                    return;
                };
                (editor_rows.start.saturating_add(row_index), x)
            }
            focus @ (CorrectionPaneFocus::ProviderConfigPath
            | CorrectionPaneFocus::ProviderId
            | CorrectionPaneFocus::ExportPath) => {
                let (field, cursor) = match focus {
                    CorrectionPaneFocus::ProviderConfigPath => (
                        InlineEditorField::ProviderConfigPath,
                        self.provider_config_path_editor.cursor_grapheme(),
                    ),
                    CorrectionPaneFocus::ProviderId => (
                        InlineEditorField::ProviderId,
                        self.provider_id_editor.cursor_grapheme(),
                    ),
                    CorrectionPaneFocus::ExportPath => (
                        InlineEditorField::ExportPath,
                        self.export_path_editor.cursor_grapheme(),
                    ),
                    _ => return,
                };
                let Some(inline) = layout
                    .inline_editor_rows
                    .iter()
                    .find(|inline| inline.field == field)
                else {
                    return;
                };
                let boundary = cursor.saturating_sub(inline.visible_graphemes.start).min(
                    inline
                        .visible_graphemes
                        .end
                        .saturating_sub(inline.visible_graphemes.start),
                );
                let Some(x) = inline.boundary_x.get(boundary).copied() else {
                    return;
                };
                (inline.row_index, x)
            }
            CorrectionPaneFocus::None => return,
        };
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let client_width = i32::try_from(width).unwrap_or(i32::MAX);
        let pane_left = correction_pane_left_edge_i32(client_width);
        let x = pane_left
            .saturating_add(CORRECTION_PANE_PADDING_PX)
            .saturating_add(x_offset)
            .clamp(0, client_width.saturating_sub(1).max(0));
        let y = CORRECTION_PANE_PADDING_PX.saturating_add(
            i32::try_from(row)
                .unwrap_or(i32::MAX)
                .saturating_mul(CORRECTION_PANE_ROW_HEIGHT_PX),
        );
        window.set_ime_allowed(true);
        window.set_ime_cursor_area(
            PhysicalPosition::new(x, y),
            PhysicalSize::new(1, u32::try_from(CORRECTION_PANE_ROW_HEIGHT_PX).unwrap_or(1)),
        );
    }

    fn focused_insert_text(&mut self, text: &str) {
        if self.read_only_project.is_some()
            && matches!(
                self.correction_focus,
                CorrectionPaneFocus::CorrectionEditor
                    | CorrectionPaneFocus::ProviderConfigPath
                    | CorrectionPaneFocus::ProviderId
            )
        {
            self.correction_panel_status =
                "Text editing is disabled in the verified read-only project view.".to_owned();
            self.request_redraw();
            return;
        }
        if self.correction_focus.is_text_field() && !self.prepare_focused_text_input() {
            return;
        }
        if matches!(
            self.correction_focus,
            CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
        ) && self.provider_setup_fields_locked()
        {
            self.correction_panel_status =
                "Provider configuration is locked while Convert is active.".to_owned();
            self.request_redraw();
            return;
        }
        let result = match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor => {
                if self.pending_correction.is_some() {
                    return;
                }
                self.correction_session
                    .as_mut()
                    .map(|session| session.insert_text(text))
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                Some(self.provider_config_path_editor.insert_text(text))
            }
            CorrectionPaneFocus::ProviderId => Some(self.provider_id_editor.insert_text(text)),
            CorrectionPaneFocus::ExportPath => Some(self.export_path_editor.insert_text(text)),
            CorrectionPaneFocus::None => None,
        };
        self.note_editor_result(result);
    }

    fn focused_insert_newline(&mut self) {
        if self.read_only_project.is_some()
            && self.correction_focus == CorrectionPaneFocus::CorrectionEditor
        {
            self.correction_panel_status =
                "Correction editing is disabled in the verified read-only project view.".to_owned();
            self.request_redraw();
            return;
        }
        if matches!(
            self.correction_focus,
            CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
        ) && self.provider_setup_fields_locked()
        {
            self.correction_panel_status =
                "Provider configuration is locked while Convert is active.".to_owned();
            self.request_redraw();
            return;
        }
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                let result = self
                    .correction_session
                    .as_mut()
                    .map(|session| session.insert_newline());
                self.note_editor_result(result);
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                let result = self.provider_config_path_editor.insert_newline();
                self.note_editor_result(Some(result));
            }
            CorrectionPaneFocus::ProviderId => {
                let result = self.provider_id_editor.insert_newline();
                self.note_editor_result(Some(result));
            }
            CorrectionPaneFocus::ExportPath => {
                let result = self.export_path_editor.insert_newline();
                self.note_editor_result(Some(result));
            }
            _ => {}
        }
    }

    fn focused_delete(&mut self, backward: bool) {
        if self.read_only_project.is_some()
            && matches!(
                self.correction_focus,
                CorrectionPaneFocus::CorrectionEditor
                    | CorrectionPaneFocus::ProviderConfigPath
                    | CorrectionPaneFocus::ProviderId
            )
        {
            self.correction_panel_status =
                "Text editing is disabled in the verified read-only project view.".to_owned();
            self.request_redraw();
            return;
        }
        if matches!(
            self.correction_focus,
            CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
        ) && self.provider_setup_fields_locked()
        {
            self.correction_panel_status =
                "Provider configuration is locked while Convert is active.".to_owned();
            self.request_redraw();
            return;
        }
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                let result = self.correction_session.as_mut().map(|session| {
                    if backward {
                        session.delete_backward()
                    } else {
                        session.delete_forward()
                    }
                });
                self.note_editor_result(result);
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                let result = if backward {
                    self.provider_config_path_editor.delete_backward()
                } else {
                    self.provider_config_path_editor.delete_forward()
                };
                self.note_editor_result(Some(result));
            }
            CorrectionPaneFocus::ProviderId => {
                let result = if backward {
                    self.provider_id_editor.delete_backward()
                } else {
                    self.provider_id_editor.delete_forward()
                };
                self.note_editor_result(Some(result));
            }
            CorrectionPaneFocus::ExportPath => {
                let result = if backward {
                    self.export_path_editor.delete_backward()
                } else {
                    self.export_path_editor.delete_forward()
                };
                self.note_editor_result(Some(result));
            }
            _ => {}
        }
    }

    fn focused_move_cursor(&mut self, right: bool, extend: bool) {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                if let Some(session) = self.correction_session.as_mut() {
                    match (right, extend) {
                        (true, true) => session.move_cursor_right_extending_selection(),
                        (false, true) => session.move_cursor_left_extending_selection(),
                        (true, false) => session.move_cursor_right(),
                        (false, false) => session.move_cursor_left(),
                    }
                }
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                move_text_editor_cursor(&mut self.provider_config_path_editor, right, extend)
            }
            CorrectionPaneFocus::ProviderId => {
                move_text_editor_cursor(&mut self.provider_id_editor, right, extend)
            }
            CorrectionPaneFocus::ExportPath => {
                move_text_editor_cursor(&mut self.export_path_editor, right, extend)
            }
            _ => {}
        }
        self.request_redraw();
        self.update_ime_cursor_area();
    }

    fn focused_move_vertical(&mut self, down: bool, extend: bool) {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                let visual_rows = self.refresh_pane_text_measurement_target().and_then(|()| {
                    if let Some(session) = self.correction_session.as_ref() {
                        measured_editor_display_rows(
                            session.editor(),
                            self.correction_pane_text_width_px(),
                            &mut self.pane_text_measurements,
                        )
                        .map(|rows| {
                            rows.into_iter()
                                .map(|(_, range, _)| range)
                                .collect::<Vec<_>>()
                        })
                    } else {
                        Ok(Vec::new())
                    }
                });
                match visual_rows {
                    Ok(visual_rows) => {
                        if let Some(session) = self.correction_session.as_mut() {
                            session.move_cursor_on_visual_rows(
                                &visual_rows,
                                if down { 1 } else { -1 },
                                extend,
                            );
                        }
                    }
                    Err(_) => {
                        self.correction_panel_status =
                            "Text measurement is unavailable; correction editing is paused."
                                .to_owned();
                    }
                }
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                if down {
                    self.provider_config_path_editor.move_cursor_down(extend);
                } else {
                    self.provider_config_path_editor.move_cursor_up(extend);
                }
            }
            CorrectionPaneFocus::ProviderId => {
                if down {
                    self.provider_id_editor.move_cursor_down(extend);
                } else {
                    self.provider_id_editor.move_cursor_up(extend);
                }
            }
            CorrectionPaneFocus::ExportPath => {
                if down {
                    self.export_path_editor.move_cursor_down(extend);
                } else {
                    self.export_path_editor.move_cursor_up(extend);
                }
            }
            _ => {}
        }
        self.request_redraw();
        self.update_ime_cursor_area();
    }

    fn focused_move_line_edge(&mut self, end: bool, extend: bool) {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                if let Some(session) = self.correction_session.as_mut() {
                    if end {
                        session.move_to_line_end(extend);
                    } else {
                        session.move_to_line_start(extend);
                    }
                }
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                if end {
                    self.provider_config_path_editor.move_to_line_end(extend);
                } else {
                    self.provider_config_path_editor.move_to_line_start(extend);
                }
            }
            CorrectionPaneFocus::ProviderId => {
                if end {
                    self.provider_id_editor.move_to_line_end(extend);
                } else {
                    self.provider_id_editor.move_to_line_start(extend);
                }
            }
            CorrectionPaneFocus::ExportPath => {
                if end {
                    self.export_path_editor.move_to_line_end(extend);
                } else {
                    self.export_path_editor.move_to_line_start(extend);
                }
            }
            _ => {}
        }
        self.request_redraw();
        self.update_ime_cursor_area();
    }

    fn focused_set_cursor(&mut self, cursor: usize) {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                if let Some(session) = self.correction_session.as_mut() {
                    session.set_cursor_grapheme(cursor);
                }
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                self.provider_config_path_editor.set_cursor_grapheme(cursor)
            }
            CorrectionPaneFocus::ProviderId => self.provider_id_editor.set_cursor_grapheme(cursor),
            CorrectionPaneFocus::ExportPath => self.export_path_editor.set_cursor_grapheme(cursor),
            _ => {}
        }
        self.request_redraw();
        self.update_ime_cursor_area();
    }

    fn focused_select_graphemes(&mut self, start: usize, end: usize) {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                if let Some(session) = self.correction_session.as_mut() {
                    session.select_graphemes(start, end);
                }
            }
            CorrectionPaneFocus::ProviderConfigPath => self
                .provider_config_path_editor
                .select_graphemes(start, end),
            CorrectionPaneFocus::ProviderId => self.provider_id_editor.select_graphemes(start, end),
            CorrectionPaneFocus::ExportPath => self.export_path_editor.select_graphemes(start, end),
            _ => {}
        }
        self.request_redraw();
    }

    fn correction_text_caret_at(&mut self, cursor: (f64, f64)) -> Option<usize> {
        let (width, height) = self.client_size?;
        let client_width = i32::try_from(width).unwrap_or(i32::MAX);
        let client_height = i32::try_from(height).unwrap_or(i32::MAX);
        let pane_left = correction_pane_left_edge_i32(client_width);
        let x = cursor.0.floor() as i32;
        let y = cursor.1.floor() as i32;
        let local_y = y.saturating_sub(CORRECTION_PANE_PADDING_PX);
        if !correction_pane_contains_client_point(
            i64::from(x),
            i64::from(y),
            i64::from(client_width),
            i64::from(client_height),
        ) {
            return None;
        }
        let row = usize::try_from(local_y / CORRECTION_PANE_ROW_HEIGHT_PX).ok()?;
        let layout = self.correction_pane_layout().ok()?;
        let rows = layout.editor_rows?;
        if !rows.contains(&row) {
            return None;
        }
        let relative_row = row.saturating_sub(rows.start);
        let range = layout.editor_grapheme_ranges.get(relative_row)?;
        let boundary_x = layout.editor_row_hit_offsets.get(relative_row)?;
        let content_x = x
            .saturating_sub(pane_left)
            .saturating_sub(CORRECTION_PANE_PADDING_PX)
            .max(0);
        let column = nearest_grapheme_boundary(boundary_x, content_x);
        Some(
            range
                .start
                .saturating_add(column.min(range.end.saturating_sub(range.start))),
        )
    }

    fn handle_correction_mouse_button(&mut self, button: MouseButton, state: ElementState) -> bool {
        if button == MouseButton::Left
            && state == ElementState::Released
            && self.correction_mouse_selecting
        {
            if let (Some(cursor), Some(anchor)) = (
                self.canvas_cursor_client,
                self.correction_mouse_selection_anchor,
            ) && let Some(caret) = self.correction_text_caret_at(cursor)
            {
                self.focused_select_graphemes(anchor, caret);
            }
            self.correction_mouse_selecting = false;
            return true;
        }
        if state == ElementState::Released
            && ((button == MouseButton::Left
                && (self.canvas_selection_drag_start.is_some()
                    || self.canvas_move_drag_start.is_some()))
                || (matches!(button, MouseButton::Middle | MouseButton::Right)
                    && self.canvas_pan_drag_last.is_some()))
        {
            // A gesture that began on the canvas keeps its original owner even
            // when its release lands over the overlay pane.
            return false;
        }
        let Some(cursor) = self.canvas_cursor_client else {
            return false;
        };
        let Some((width, height)) = self.client_size else {
            return false;
        };
        let client_width = i32::try_from(width).unwrap_or(i32::MAX);
        let client_height = i32::try_from(height).unwrap_or(i32::MAX);
        let pane_left = correction_pane_left_edge_i32(client_width);
        let x = cursor.0.floor() as i32;
        let y = cursor.1.floor() as i32;
        if !correction_pane_contains_client_point(
            i64::from(x),
            i64::from(y),
            i64::from(client_width),
            i64::from(client_height),
        ) {
            return false;
        }
        if button != MouseButton::Left {
            return true;
        }
        if state == ElementState::Released {
            return true;
        }

        self.canvas_pan_drag_last = None;
        self.canvas_selection_drag_start = None;
        self.canvas_move_drag_start = None;
        self.canvas_scene.set_selection_rect(None);
        self.correction_mouse_selecting = false;
        let row = usize::try_from(
            y.saturating_sub(CORRECTION_PANE_PADDING_PX) / CORRECTION_PANE_ROW_HEIGHT_PX,
        )
        .unwrap_or(usize::MAX);
        let Ok(layout) = self.correction_pane_layout() else {
            return true;
        };
        if layout.action_row == Some(row)
            || layout.format_row == Some(row)
            || layout.project_action_row == Some(row)
        {
            let action_offset = x
                .saturating_sub(pane_left)
                .saturating_sub(CORRECTION_PANE_PADDING_PX);
            let targets = if layout.project_action_row == Some(row) {
                &layout.project_action_hit_targets
            } else if layout.action_row == Some(row) {
                &layout.action_hit_targets
            } else {
                &layout.format_hit_targets
            };
            if let Some((_, action)) = targets
                .iter()
                .find(|(target, _)| target.contains(&action_offset))
            {
                self.dispatch_pane_action(*action);
            }
            return true;
        }
        if layout.load_config_row == Some(row) {
            self.dispatch_pane_action(CorrectionPaneAction::LoadProviderConfig);
            return true;
        }
        if layout.provider_path_row == Some(row) {
            let cursor = inline_editor_cursor_at(
                &layout,
                InlineEditorField::ProviderConfigPath,
                row,
                x.saturating_sub(pane_left)
                    .saturating_sub(CORRECTION_PANE_PADDING_PX),
            )
            .unwrap_or_default();
            if !self.set_correction_focus(CorrectionPaneFocus::ProviderConfigPath) {
                return true;
            }
            self.provider_config_path_editor
                .set_cursor_grapheme(cursor.min(self.provider_config_path_editor.grapheme_count()));
            self.update_ime_cursor_area();
            return true;
        }
        if layout.provider_id_row == Some(row) {
            let cursor = inline_editor_cursor_at(
                &layout,
                InlineEditorField::ProviderId,
                row,
                x.saturating_sub(pane_left)
                    .saturating_sub(CORRECTION_PANE_PADDING_PX),
            )
            .unwrap_or_default();
            if !self.set_correction_focus(CorrectionPaneFocus::ProviderId) {
                return true;
            }
            self.provider_id_editor
                .set_cursor_grapheme(cursor.min(self.provider_id_editor.grapheme_count()));
            self.update_ime_cursor_area();
            return true;
        }
        if layout.export_path_row == Some(row) {
            let cursor = inline_editor_cursor_at(
                &layout,
                InlineEditorField::ExportPath,
                row,
                x.saturating_sub(pane_left)
                    .saturating_sub(CORRECTION_PANE_PADDING_PX),
            )
            .unwrap_or_default();
            if !self.set_correction_focus(CorrectionPaneFocus::ExportPath) {
                return true;
            }
            self.export_path_editor
                .set_cursor_grapheme(cursor.min(self.export_path_editor.grapheme_count()));
            self.update_ime_cursor_area();
            return true;
        }
        if layout
            .editor_rows
            .as_ref()
            .is_some_and(|rows| rows.contains(&row))
        {
            if !self.set_correction_focus(CorrectionPaneFocus::CorrectionEditor) {
                return true;
            }
            self.correction_editor_browse_mode = false;
            if self.correction_focus == CorrectionPaneFocus::CorrectionEditor {
                let Some(caret) = self.correction_text_caret_at(cursor) else {
                    return true;
                };
                self.focused_set_cursor(caret);
                self.correction_mouse_selection_anchor = Some(caret);
                self.correction_mouse_selecting = true;
            }
            return true;
        }
        self.set_correction_focus(CorrectionPaneFocus::None);
        true
    }

    fn handle_focused_text_key(&mut self, event: &winit::event::KeyEvent) -> bool {
        if !self.correction_focus.is_text_field() {
            return false;
        }
        if event.logical_key == Key::Named(NamedKey::AltGraph) {
            self.alt_graph_active = event.state == ElementState::Pressed;
            return true;
        }
        if !self.prepare_focused_text_input() {
            return true;
        }
        if !should_process_focused_text_key(event.state, event.repeat) {
            return true;
        }
        if self.read_only_project.is_some() {
            match self.correction_focus {
                CorrectionPaneFocus::CorrectionEditor => {
                    let control = self.canvas_modifiers.control_key();
                    let shift = self.canvas_modifiers.shift_key();
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::Escape) => {
                            self.set_correction_focus(CorrectionPaneFocus::None);
                        }
                        PhysicalKey::Code(KeyCode::ArrowLeft) => {
                            self.focused_move_cursor(false, shift)
                        }
                        PhysicalKey::Code(KeyCode::ArrowRight) => {
                            self.focused_move_cursor(true, shift)
                        }
                        PhysicalKey::Code(KeyCode::ArrowUp) => {
                            self.focused_move_vertical(false, shift)
                        }
                        PhysicalKey::Code(KeyCode::ArrowDown) => {
                            self.focused_move_vertical(true, shift)
                        }
                        PhysicalKey::Code(KeyCode::Home) => {
                            self.focused_move_line_edge(false, shift)
                        }
                        PhysicalKey::Code(KeyCode::End) => self.focused_move_line_edge(true, shift),
                        PhysicalKey::Code(KeyCode::KeyA) if control => self.focused_select_all(),
                        PhysicalKey::Code(KeyCode::KeyC) if control => self.copy_focused_text(),
                        _ => {
                            self.correction_panel_status =
                                "Correction text is read-only; use Copy to copy saved text."
                                    .to_owned();
                            self.request_redraw();
                        }
                    }
                    return true;
                }
                CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId => {
                    self.correction_panel_status =
                        "Provider setup is disabled in the verified read-only project view."
                            .to_owned();
                    self.request_redraw();
                    return true;
                }
                CorrectionPaneFocus::ExportPath | CorrectionPaneFocus::None => {}
            }
        }
        if self.correction_focus == CorrectionPaneFocus::CorrectionEditor
            && self.pending_correction.is_some()
        {
            self.correction_panel_status =
                "Editing is paused while the correction is saving.".to_owned();
            self.request_redraw();
            return true;
        }
        if matches!(
            self.correction_focus,
            CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
        ) && self.provider_setup_fields_locked()
        {
            self.correction_panel_status =
                "Provider configuration is locked while Convert is active.".to_owned();
            self.request_redraw();
            return true;
        }
        if self.focused_ime_preedit_active() {
            if event.physical_key == PhysicalKey::Code(KeyCode::Escape) {
                match self.correction_focus {
                    CorrectionPaneFocus::CorrectionEditor => {
                        if let Some(session) = self.correction_session.as_mut() {
                            session.cancel_ime_preedit();
                        }
                    }
                    CorrectionPaneFocus::ProviderConfigPath => {
                        self.provider_config_path_editor.cancel_preedit();
                    }
                    CorrectionPaneFocus::ProviderId => {
                        self.provider_id_editor.cancel_preedit();
                    }
                    CorrectionPaneFocus::ExportPath => {
                        self.export_path_editor.cancel_preedit();
                    }
                    CorrectionPaneFocus::None => {}
                }
                self.request_redraw();
            }
            // During composition the IME owns navigation/edit keys. In particular,
            // do not commit ordinary KeyEvent text alongside Ime::Commit.
            return true;
        }
        let control = self.canvas_modifiers.control_key();
        let shift = self.canvas_modifiers.shift_key();
        let alt_gr = self.alt_graph_active;
        let control_alt_shortcut =
            is_control_alt_shortcut(control, self.canvas_modifiers.alt_key(), alt_gr);
        if control_alt_shortcut {
            return true;
        }
        match event.physical_key {
            PhysicalKey::Code(KeyCode::Escape) => {
                if self.correction_focus == CorrectionPaneFocus::CorrectionEditor {
                    self.cancel_correction_draft();
                } else {
                    self.set_correction_focus(CorrectionPaneFocus::None);
                }
            }
            PhysicalKey::Code(KeyCode::Enter)
                if control && self.correction_focus == CorrectionPaneFocus::CorrectionEditor =>
            {
                self.save_correction()
            }
            PhysicalKey::Code(KeyCode::Enter) if control => {}
            PhysicalKey::Code(KeyCode::Enter) => self.focused_insert_newline(),
            PhysicalKey::Code(KeyCode::Backspace) => self.focused_delete(true),
            PhysicalKey::Code(KeyCode::Delete) => self.focused_delete(false),
            PhysicalKey::Code(KeyCode::ArrowLeft) => self.focused_move_cursor(false, shift),
            PhysicalKey::Code(KeyCode::ArrowRight) => self.focused_move_cursor(true, shift),
            PhysicalKey::Code(KeyCode::ArrowUp) => self.focused_move_vertical(false, shift),
            PhysicalKey::Code(KeyCode::ArrowDown) => self.focused_move_vertical(true, shift),
            PhysicalKey::Code(KeyCode::Home) => self.focused_move_line_edge(false, shift),
            PhysicalKey::Code(KeyCode::End) => self.focused_move_line_edge(true, shift),
            PhysicalKey::Code(KeyCode::KeyA) if control => self.focused_select_all(),
            PhysicalKey::Code(KeyCode::KeyC) if control => self.copy_focused_text(),
            PhysicalKey::Code(KeyCode::KeyV) if control => self.paste_focused_text(),
            PhysicalKey::Code(KeyCode::KeyZ) if control => self.focused_undo_redo(false),
            PhysicalKey::Code(KeyCode::KeyY) if control => self.focused_undo_redo(true),
            PhysicalKey::Code(KeyCode::KeyS)
                if control && self.correction_focus == CorrectionPaneFocus::CorrectionEditor =>
            {
                self.save_correction()
            }
            _ => {
                // With the pinned Winit Windows backend, IME WM_CHAR messages
                // without a pending key event are dropped by its keyboard
                // builder and delivered through Ime::Commit instead. During
                // visible preedit the guard above also suppresses KeyEvent text.
                if should_insert_keyboard_text(
                    control,
                    self.canvas_modifiers.alt_key(),
                    alt_gr,
                    self.focused_ime_preedit_active(),
                    event.text.is_some(),
                ) && let Some(text) = event.text.as_ref()
                    && !text.chars().all(char::is_control)
                {
                    self.focused_insert_text(text.as_str());
                }
            }
        }
        self.request_redraw();
        true
    }

    fn handle_ime_event(&mut self, event: Ime) {
        if !self.correction_focus.is_text_field() {
            return;
        }
        if self.read_only_project.is_some()
            && self.correction_focus != CorrectionPaneFocus::ExportPath
        {
            self.correction_panel_status =
                "IME text entry is disabled in the verified read-only project view.".to_owned();
            self.request_redraw();
            return;
        }
        if !self.prepare_focused_text_input() {
            return;
        }
        if matches!(
            self.correction_focus,
            CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
        ) && self.provider_setup_fields_locked()
        {
            self.correction_panel_status =
                "Provider configuration is locked while Convert is active.".to_owned();
            self.request_redraw();
            return;
        }
        match event {
            Ime::Enabled => self.update_ime_cursor_area(),
            Ime::Preedit(text, _) => {
                if self.correction_focus == CorrectionPaneFocus::CorrectionEditor
                    && self.pending_correction.is_some()
                {
                    return;
                }
                let result = match self.correction_focus {
                    CorrectionPaneFocus::CorrectionEditor => self
                        .correction_session
                        .as_mut()
                        .map(|session| session.update_ime_preedit(&text).map(|()| true)),
                    CorrectionPaneFocus::ProviderConfigPath => {
                        let has_composition = !text.is_empty();
                        Some(
                            self.provider_config_path_editor
                                .update_preedit(&text)
                                .map(|()| has_composition),
                        )
                    }
                    CorrectionPaneFocus::ProviderId => {
                        let has_composition = !text.is_empty();
                        Some(
                            self.provider_id_editor
                                .update_preedit(&text)
                                .map(|()| has_composition),
                        )
                    }
                    CorrectionPaneFocus::ExportPath => Some(
                        self.export_path_editor
                            .update_preedit(&text)
                            .map(|()| false),
                    ),
                    CorrectionPaneFocus::None => None,
                };
                self.note_editor_result(result);
            }
            Ime::Commit(text) => {
                if self.correction_focus == CorrectionPaneFocus::CorrectionEditor
                    && self.pending_correction.is_some()
                {
                    return;
                }
                let result = match self.correction_focus {
                    CorrectionPaneFocus::CorrectionEditor => self
                        .correction_session
                        .as_mut()
                        .map(|session| session.commit_ime_text(&text)),
                    CorrectionPaneFocus::ProviderConfigPath => {
                        Some(self.provider_config_path_editor.commit_ime_text(&text))
                    }
                    CorrectionPaneFocus::ProviderId => {
                        Some(self.provider_id_editor.commit_ime_text(&text))
                    }
                    CorrectionPaneFocus::ExportPath => {
                        Some(self.export_path_editor.commit_ime_text(&text))
                    }
                    CorrectionPaneFocus::None => None,
                };
                self.note_editor_result(result);
            }
            Ime::Disabled => {
                if self.focused_ime_preedit_active() {
                    self.correction_panel_status =
                        "IME composition paused and remains unsaved; refocus to finish it or press Escape to explicitly cancel it.".to_owned();
                }
                self.request_redraw();
            }
        }
    }

    fn focused_select_all(&mut self) {
        match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => {
                if let Some(session) = self.correction_session.as_mut() {
                    session.select_all();
                }
            }
            CorrectionPaneFocus::ProviderConfigPath => {
                self.provider_config_path_editor.select_all()
            }
            CorrectionPaneFocus::ProviderId => self.provider_id_editor.select_all(),
            CorrectionPaneFocus::ExportPath => self.export_path_editor.select_all(),
            _ => {}
        }
        self.request_redraw();
    }

    fn focused_undo_redo(&mut self, redo: bool) {
        if self.read_only_project.is_some()
            && self.correction_focus != CorrectionPaneFocus::ExportPath
        {
            self.correction_panel_status =
                "Text editing is disabled in the verified read-only project view.".to_owned();
            self.request_redraw();
            return;
        }
        let changed = match self.correction_focus {
            CorrectionPaneFocus::CorrectionEditor if self.pending_correction.is_none() => self
                .correction_session
                .as_mut()
                .is_some_and(|session| if redo { session.redo() } else { session.undo() }),
            CorrectionPaneFocus::ProviderConfigPath => {
                if redo {
                    self.provider_config_path_editor.redo()
                } else {
                    self.provider_config_path_editor.undo()
                }
            }
            CorrectionPaneFocus::ProviderId => {
                if redo {
                    self.provider_id_editor.redo()
                } else {
                    self.provider_id_editor.undo()
                }
            }
            CorrectionPaneFocus::ExportPath => {
                if redo {
                    self.export_path_editor.redo()
                } else {
                    self.export_path_editor.undo()
                }
            }
            _ => false,
        };
        if changed {
            if matches!(
                self.correction_focus,
                CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
            ) {
                self.mark_provider_setup_changed();
            } else {
                self.correction_panel_status = if redo {
                    "Draft redone; Save is still required.".to_owned()
                } else {
                    "Draft undo applied; Save is still required.".to_owned()
                };
            }
        }
        self.request_redraw();
    }

    fn note_editor_result(&mut self, result: Option<Result<bool, journal::JournalError>>) {
        match result {
            Some(Err(_)) => {
                self.correction_panel_status =
                    "Text edit exceeds the correction or setup field limits.".to_owned();
            }
            Some(Ok(true))
                if matches!(
                    self.correction_focus,
                    CorrectionPaneFocus::ProviderConfigPath | CorrectionPaneFocus::ProviderId
                ) =>
            {
                self.mark_provider_setup_changed();
            }
            Some(Ok(_)) => self.correction_panel_status.clear(),
            None => {}
        }
        self.request_redraw();
        self.update_ime_cursor_area();
    }

    fn mark_provider_setup_changed(&mut self) {
        self.local_convert_provider = None;
        self.correction_panel_status =
            "Provider settings changed; click Load config before Convert.".to_owned();
    }

    fn load_local_provider_from_pane(&mut self) {
        if self.read_only_project.is_some() {
            self.correction_panel_status =
                "Provider setup is disabled in the verified read-only project view".to_owned();
            self.request_redraw();
            return;
        }
        if self.has_active_ime_preedit() {
            self.correction_panel_status =
                "Finish or explicitly cancel the active IME composition before loading provider settings."
                    .to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_convert.is_some() || self.provider_worker.is_some() {
            self.correction_panel_status =
                "Load a provider configuration only after the current Convert has ended."
                    .to_owned();
            self.request_redraw();
            return;
        }
        if self.provider_config_path_editor.has_preedit() || self.provider_id_editor.has_preedit() {
            self.correction_panel_status =
                "Finish or cancel the active IME composition before loading config.".to_owned();
            self.request_redraw();
            return;
        }
        let path_text = self.provider_config_path_editor.text().trim();
        let provider_id = self.provider_id_editor.text().trim();
        if path_text.is_empty() {
            self.correction_panel_status =
                "Enter a local provider configuration path first.".to_owned();
            self.request_redraw();
            return;
        }
        let selection = (!provider_id.is_empty()).then_some(provider_id);
        match LocalConvertProviderV1::load(Path::new(path_text), selection) {
            Ok(provider) => {
                self.local_convert_provider = Some(provider);
                self.correction_panel_status =
                    "Provider configuration loaded; no worker was launched.".to_owned();
            }
            Err(_) => {
                self.local_convert_provider = None;
                self.provider_worker = None;
                self.correction_panel_status =
                    "Provider configuration could not be loaded; check the local file and ID."
                        .to_owned();
            }
        }
        self.request_redraw();
    }

    fn dispatch_pane_action(&mut self, action: CorrectionPaneAction) {
        if self.close_state != CloseState::Open {
            return;
        }
        if matches!(
            action,
            CorrectionPaneAction::NewProject | CorrectionPaneAction::OpenProject
        ) {
            self.launch_project_window(action == CorrectionPaneAction::OpenProject);
            return;
        }
        if self.read_only_project.is_some()
            && !matches!(
                action,
                CorrectionPaneAction::Copy
                    | CorrectionPaneAction::Export
                    | CorrectionPaneAction::ToggleMarkdown
                    | CorrectionPaneAction::ToggleHtml
                    | CorrectionPaneAction::ToggleDocx
                    | CorrectionPaneAction::TogglePdf
            )
        {
            self.correction_panel_status =
                "This verified project is read-only; editing and Convert are disabled.".to_owned();
            self.request_redraw();
            return;
        }
        if self.deferred_capture_batch.is_some() {
            if self.deferred_pane_actions.len() >= MAX_DEFERRED_PANE_ACTIONS
                || self.deferred_pane_actions.try_reserve(1).is_err()
            {
                self.correction_panel_status =
                    "Pane action queue is full while capture waits for storage.".to_owned();
                self.request_redraw();
                return;
            }
            self.deferred_pane_actions.push(action);
            self.correction_panel_status =
                "Pane action queued behind pending pen capture.".to_owned();
            self.request_redraw();
            return;
        }
        match action {
            CorrectionPaneAction::NewProject => self.launch_project_window(false),
            CorrectionPaneAction::OpenProject => self.launch_project_window(true),
            CorrectionPaneAction::Convert => self.start_or_cancel_convert(),
            CorrectionPaneAction::Save => self.save_correction(),
            CorrectionPaneAction::Reset => self.reset_correction_draft(),
            CorrectionPaneAction::Cancel => self.cancel_correction_draft(),
            CorrectionPaneAction::Copy => self.copy_correction_text(),
            CorrectionPaneAction::Export => self.start_export(),
            CorrectionPaneAction::ToggleMarkdown => {
                self.toggle_export_format(export::ExportFormat::Markdown)
            }
            CorrectionPaneAction::ToggleHtml => {
                self.toggle_export_format(export::ExportFormat::Html)
            }
            CorrectionPaneAction::ToggleDocx => {
                self.toggle_export_format(export::ExportFormat::Docx)
            }
            CorrectionPaneAction::TogglePdf => self.toggle_export_format(export::ExportFormat::Pdf),
            CorrectionPaneAction::LoadProviderConfig => self.load_local_provider_from_pane(),
        }
    }

    fn safe_project_picker_directory(&mut self) -> Option<PathBuf> {
        match user_data::project_picker_directory() {
            Ok(directory) => Some(directory),
            Err(_) => {
                let message = "Windows could not find a user folder to open the project picker. The current directory was not used.";
                self.correction_panel_status = message.to_owned();
                self.show_owned_error("Project location unavailable", message);
                self.request_redraw();
                None
            }
        }
    }

    fn launch_project_window(&mut self, open_existing: bool) {
        let capture_stopped_at_capacity = self.capture_mode == CaptureMode::DirectWmPointer
            && self.project_capacity_recovery.is_some();
        let has_active_owner_contact = if capture_stopped_at_capacity {
            self.direct_ui_pointer_owners
                .has_active_non_canvas_contact()
        } else {
            self.direct_ui_pointer_owners.has_active_contact()
        };
        if self.has_active_ime_preedit()
            || (self.direct_input_tracker.active_stroke_count() > 0 && !capture_stopped_at_capacity)
            || self.canvas_tool_gesture_tracker.has_active_gesture()
            || has_active_owner_contact
            || (self.deferred_capture_batch.is_some() && !capture_stopped_at_capacity)
            || self.canvas_selection_drag_start.is_some()
            || self.canvas_move_drag_start.is_some()
            || self.canvas_pan_drag_last.is_some()
        {
            self.correction_panel_status =
                "Finish the active text composition, pen stroke, or canvas gesture before opening another project. This project remains unchanged.".to_owned();
            self.defer_owned_modal_request(DeferredOwnedModalRequest::ProjectDialog {
                open_existing,
            });
            self.request_redraw();
            return;
        }
        #[cfg(test)]
        if let Some(launches) = self.project_window_launch_override.as_mut() {
            launches.push(open_existing);
            return;
        }
        let directories = user_data::app_directories().ok();
        let mut cleanup_created_directories = None;
        let kind = if open_existing {
            project_dialog::ProjectDialogKind::Open
        } else {
            project_dialog::ProjectDialogKind::New
        };
        let initial_directory = match directories.as_ref() {
            Some(directories) if open_existing => {
                if directories.projects.is_dir() {
                    directories.projects.clone()
                } else if directories.root.is_dir() {
                    directories.root.clone()
                } else if directories.local_app_data.is_dir() {
                    directories.local_app_data.clone()
                } else {
                    let Some(directory) = self.safe_project_picker_directory() else {
                        return;
                    };
                    directory
                }
            }
            Some(directories) => {
                let app_root_created_for_dialog = !directories.root.is_dir();
                let projects_directory_created_for_dialog = !directories.projects.is_dir();
                if let Err(error) = std::fs::create_dir_all(&directories.projects) {
                    cleanup_empty_project_dialog_directories(
                        directories,
                        projects_directory_created_for_dialog,
                        app_root_created_for_dialog,
                    );
                    self.correction_panel_status = format!(
                        "The default project folder could not be opened ({error}); choose another user folder."
                    );
                    let Some(directory) = self.safe_project_picker_directory() else {
                        return;
                    };
                    directory
                } else {
                    cleanup_created_directories = Some((
                        projects_directory_created_for_dialog,
                        app_root_created_for_dialog,
                    ));
                    directories.projects.clone()
                }
            }
            None => {
                self.correction_panel_status =
                    "LocalAppData is unavailable; choose a project folder.".to_owned();
                let Some(directory) = self.safe_project_picker_directory() else {
                    return;
                };
                directory
            }
        };
        let cleanup_dialog_directories = || {
            if let (Some(directories), Some((projects_created, root_created))) =
                (directories.as_ref(), cleanup_created_directories)
            {
                cleanup_empty_project_dialog_directories(
                    directories,
                    projects_created,
                    root_created,
                );
            }
        };
        let dialog_operation =
            |owner| project_dialog::choose_project_path(owner, &initial_directory, kind);
        let dialog_result = if capture_stopped_at_capacity {
            self.with_capacity_recovery_owned_modal(dialog_operation)
        } else {
            self.with_owned_modal(dialog_operation)
        };
        let dialog_result = match dialog_result {
            Ok(result) => result,
            Err(error) => {
                cleanup_dialog_directories();
                self.correction_panel_status =
                    format!("Project selection was not opened. {}", error.status());
                if matches!(
                    error,
                    OwnedModalError::PendingCapture | OwnedModalError::ActiveInteraction
                ) {
                    self.defer_owned_modal_request(DeferredOwnedModalRequest::ProjectDialog {
                        open_existing,
                    });
                }
                self.request_redraw();
                return;
            }
        };
        let selection = match dialog_result {
            Ok(selection) => selection,
            Err(error) => {
                cleanup_dialog_directories();
                let message = format!("Project selection failed: {error}");
                self.correction_panel_status = message.clone();
                self.show_owned_error("Project selection failed", &message);
                return;
            }
        };
        let Some(request) = project_dialog::project_launch_request(kind, selection) else {
            cleanup_dialog_directories();
            return;
        };
        let project_path = request.path;
        let open_existing = request.open_existing;
        if open_existing
            && let (Ok(selected), Ok(current)) = (
                project_path.canonicalize(),
                self.project_path.canonicalize(),
            )
            && selected == current
        {
            let message = "This project is already open in the current window.";
            self.correction_panel_status = message.to_owned();
            self.show_owned_error("Project already open", message);
            return;
        }

        let capture_mode = match self.capture_mode {
            CaptureMode::DirectWmPointer => "direct",
            CaptureMode::Wintab => "wintab",
        };
        let provider_config = self.provider_config_path_editor.text();
        let provider_id = self.provider_id_editor.text();
        let provider_config = (!provider_config.is_empty()).then(|| OsStr::new(provider_config));
        let provider_id = (!provider_id.is_empty()).then(|| OsStr::new(provider_id));
        match project_dialog::launch_project_window(
            &project_path,
            open_existing,
            capture_mode,
            provider_config,
            provider_id,
        ) {
            Ok(child) => {
                drop(child);
                self.correction_panel_status = if open_existing {
                    "Project opened in a new window; this project remains unchanged.".to_owned()
                } else {
                    "New project started in a new window; this project remains unchanged."
                        .to_owned()
                };
            }
            Err(error) => {
                let message = format!("Could not start a project window: {error}");
                self.correction_panel_status = message.clone();
                self.show_owned_error("Could not start project", &message);
            }
        }
        self.request_redraw();
    }

    fn toggle_export_format(&mut self, format: export::ExportFormat) {
        let mut formats = self.export_formats;
        if !formats.toggle(format) {
            self.correction_panel_status = "Keep at least one export format selected.".to_owned();
        } else {
            self.export_formats = formats;
            self.correction_panel_status = format!(
                "Selected export formats: {}.",
                self.export_formats.selected_names()
            );
        }
        self.request_redraw();
    }

    fn start_export(&mut self) {
        if self.pending_export.is_some() {
            self.cancel_export();
            return;
        }
        if (self.project_writer.is_none() && self.read_only_project.is_none())
            || self.project_incomplete_reason.is_some()
            || self.pending_convert.is_some()
            || self.pending_correction.is_some()
            || self.deferred_capture_batch.is_some()
            || self.canvas_scene.has_preview_strokes()
            || self.direct_ui_pointer_owners.has_active_canvas_pointer()
            || self
                .correction_session
                .as_ref()
                .is_some_and(|session| session.is_dirty() || session.editor().has_preedit())
        {
            self.correction_panel_status =
                "Export requires a quiet, complete project with no unsaved correction.".to_owned();
            self.request_redraw();
            return;
        }
        if self.export_path_editor.has_preedit() {
            self.correction_panel_status =
                "Finish or cancel the export folder edit before exporting.".to_owned();
            self.request_redraw();
            return;
        }
        let formats = self.export_formats;
        if !formats.any() {
            self.correction_panel_status =
                "Keep at least one export format selected before exporting.".to_owned();
            self.request_redraw();
            return;
        }
        let selected_strokes = match self.canvas_scene.selected_targets() {
            Ok(selected) if !selected.is_empty() => selected,
            Ok(_) => {
                self.correction_panel_status =
                    "Select committed ink before exporting a region.".to_owned();
                self.request_redraw();
                return;
            }
            Err(_) => {
                self.correction_panel_status =
                    "Export selection exceeds its fixed limits.".to_owned();
                self.request_redraw();
                return;
            }
        };
        let (source, ink_only) = match self.correction_session.as_ref() {
            Some(session)
                if export::selected_strokes_match_binding(
                    &selected_strokes,
                    &session.projection().ink.selected_strokes,
                ) =>
            {
                (
                    PendingExportSource::Projection {
                        projection_id: session.projection_id().to_owned(),
                        ink_binding: session.projection().ink.clone(),
                    },
                    false,
                )
            }
            Some(session) => (
                PendingExportSource::InkOnly {
                    prior_projection: Some(PendingExportProjectionContext {
                        projection_id: session.projection_id().to_owned(),
                        ink_binding: session.projection().ink.clone(),
                    }),
                },
                true,
            ),
            None => (
                PendingExportSource::InkOnly {
                    prior_projection: None,
                },
                true,
            ),
        };
        let target_path = PathBuf::from(self.export_path_editor.text());
        if !export::is_absolute_local_target(&target_path) {
            self.correction_panel_status =
                "Choose an absolute local folder under an existing parent.".to_owned();
            self.request_redraw();
            return;
        }
        let Some(batch_id) = self.allocate_project_batch_id() else {
            self.correction_panel_status = "Export snapshot identifier was exhausted.".to_owned();
            self.request_redraw();
            return;
        };
        let read_only_snapshot = self
            .read_only_project
            .as_ref()
            .map(ReadOnlyExportSnapshotIdentity::from_project);
        let read_only_lease = self
            .read_only_project
            .as_ref()
            .map(journal::ReadOnlyProject::lease_token);
        let source = if let Some(snapshot) = read_only_snapshot {
            PendingExportSource::ReadOnlyVerified {
                snapshot,
                source: Box::new(source),
            }
        } else {
            source
        };
        if let Some(read_only_state) = self
            .read_only_project
            .as_ref()
            .map(|project| Arc::clone(&project.state))
        {
            self.pending_export = Some(PendingExport {
                batch_id,
                target_path,
                formats,
                source,
                read_only_lease,
                selected_strokes,
                project_generation: self.project_generation,
                view_generation: self.convert_view_generation,
                cancelled: Arc::new(AtomicBool::new(false)),
                result_receiver: None,
                worker: None,
                completed_result: None,
            });
            self.correction_panel_status = format!(
                "Read-only ink {} export queued from the frozen validated replay.",
                formats.selected_names()
            );
            self.start_export_worker(batch_id, read_only_state);
            return;
        }
        let snapshot_result = self
            .project_writer
            .as_mut()
            .map(|writer| writer.try_snapshot_for_convert(batch_id));
        match snapshot_result {
            None => {
                self.correction_panel_status =
                    "Project writer is unavailable; export was not started.".to_owned();
            }
            Some(Ok(())) => {
                self.pending_export = Some(PendingExport {
                    batch_id,
                    target_path,
                    formats,
                    source,
                    read_only_lease: None,
                    selected_strokes,
                    project_generation: self.project_generation,
                    view_generation: self.convert_view_generation,
                    cancelled: Arc::new(AtomicBool::new(false)),
                    result_receiver: None,
                    worker: None,
                    completed_result: None,
                });
                self.correction_panel_status = if ink_only {
                    format!(
                        "Ink-only {} export snapshot queued off the UI thread.",
                        formats.selected_names()
                    )
                } else {
                    format!(
                        "{} export snapshot queued off the UI thread.",
                        formats.selected_names()
                    )
                };
            }
            Some(Err(ProjectQueueError::QueueFull | ProjectQueueError::Backpressure { .. })) => {
                self.correction_panel_status =
                    "Project writer is busy; retry the export when storage catches up.".to_owned();
            }
            Some(Err(_)) => {
                self.correction_panel_status =
                    "Project writer is unavailable; export was not started.".to_owned();
            }
        }
        self.request_redraw();
    }

    fn cancel_export(&mut self) {
        if let Some(pending) = self.pending_export.as_ref() {
            pending.cancelled.store(true, Ordering::Release);
            self.correction_panel_status =
                "Export cancellation requested; owned staging cleanup is best-effort.".to_owned();
            self.request_redraw();
        }
    }

    fn start_export_worker(&mut self, batch_id: u64, state: Arc<journal::JournalReplayState>) {
        let Some(pending) = self.pending_export.as_ref() else {
            self.handle_convert_snapshot(batch_id, unwrap_export_state(state));
            return;
        };
        if pending.batch_id != batch_id || pending.result_receiver.is_some() {
            self.handle_convert_snapshot(batch_id, unwrap_export_state(state));
            return;
        }
        if pending.cancelled.load(Ordering::Acquire)
            || !self.export_context_is_current(pending)
            || self.pending_correction.is_some()
        {
            self.pending_export = None;
            self.correction_panel_status =
                "Export canceled because its selected source changed.".to_owned();
            self.request_redraw();
            return;
        }

        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let target_path = pending.target_path.clone();
        let formats = pending.formats;
        let source = match pending.source.clone() {
            PendingExportSource::ReadOnlyVerified { source, .. } => *source,
            source => source,
        };
        let read_only_lease = pending.read_only_lease.clone();
        let selected_strokes = pending.selected_strokes.clone();
        let cancelled = Arc::clone(&pending.cancelled);
        let thread = std::thread::Builder::new()
            .name(format!("lassoink-export-{batch_id}"))
            .spawn(move || {
                let _read_only_lease = read_only_lease;
                let bundle_result = match source {
                    PendingExportSource::Projection {
                        projection_id,
                        ink_binding,
                    } => export::build_selected_region_bundle_with_formats(
                        &state,
                        &projection_id,
                        &ink_binding,
                        &selected_strokes,
                        formats,
                        &cancelled,
                    ),
                    PendingExportSource::InkOnly { .. } => {
                        export::build_ink_only_bundle_with_formats(
                            &state,
                            &selected_strokes,
                            formats,
                            &cancelled,
                        )
                    }
                    PendingExportSource::ReadOnlyVerified { .. } => Err(
                        export::ExportRequestError::Export(export::ExportError::StaleSource),
                    ),
                };
                let result = bundle_result.and_then(|bundle| {
                    export::publish_export_bundle(&target_path, &bundle, batch_id, &cancelled)
                        .map_err(export::ExportRequestError::Export)
                });
                let _ = sender.send(result);
            });
        match thread {
            Ok(worker) => {
                let pending = self
                    .pending_export
                    .as_mut()
                    .expect("export request is still owned");
                pending.result_receiver = Some(receiver);
                pending.worker = Some(worker);
                self.correction_panel_status =
                    "Exporting the frozen selection; press Export again to cancel before publication."
                        .to_owned();
            }
            Err(_) => {
                self.pending_export = None;
                self.correction_panel_status =
                    "Could not start the bounded export worker.".to_owned();
            }
        }
        self.request_redraw();
    }

    fn poll_export_worker(&mut self) {
        let Some(pending) = self.pending_export.as_mut() else {
            return;
        };
        if pending.completed_result.is_none() {
            let received = pending
                .result_receiver
                .as_ref()
                .map(|receiver| receiver.try_recv());
            match received {
                Some(Ok(result)) => pending.completed_result = Some(result),
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => return,
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    pending.completed_result = Some(Err(export::ExportRequestError::Export(
                        export::ExportError::IoFailure,
                    )));
                }
            }
        }
        if pending
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return;
        }
        let worker_panicked = self
            .pending_export
            .as_mut()
            .and_then(|pending| pending.worker.take())
            .is_some_and(|worker| worker.join().is_err());
        let mut pending = self
            .pending_export
            .take()
            .expect("export result has an owner");
        let result =
            pending
                .completed_result
                .take()
                .unwrap_or(Err(export::ExportRequestError::Export(
                    export::ExportError::IoFailure,
                )));
        let selected_formats = pending.formats.selected_names();
        self.correction_panel_status = if worker_panicked {
            "Export worker stopped unexpectedly; existing files were preserved.".to_owned()
        } else {
            match result {
                Ok(()) => {
                    format!("{selected_formats} export completed with the original ink image.")
                }
                Err(export::ExportRequestError::Format { format, error }) => format!(
                    "{} export failed ({}); no files were published.",
                    format.display_name(),
                    export_error_summary(error)
                ),
                Err(export::ExportRequestError::Export(export::ExportError::Cancelled)) => {
                    "Export canceled before publication; existing files were preserved.".to_owned()
                }
                Err(export::ExportRequestError::Export(export::ExportError::DestinationExists)) => {
                    "Export target already exists; choose a new folder.".to_owned()
                }
                Err(export::ExportRequestError::Export(export::ExportError::InvalidTarget)) => {
                    "Choose an absolute local export folder.".to_owned()
                }
                Err(export::ExportRequestError::Export(
                    export::ExportError::InvalidSelection | export::ExportError::StaleSource,
                )) => "Export canceled because the selected source is stale.".to_owned(),
                Err(export::ExportRequestError::Export(export::ExportError::InvalidText)) => {
                    "Export text is invalid or exceeds its fixed bound.".to_owned()
                }
                Err(export::ExportRequestError::Export(export::ExportError::InkUnavailable)) => {
                    "Selected ink could not be rendered; no text-only bundle was published."
                        .to_owned()
                }
                Err(export::ExportRequestError::Export(
                    export::ExportError::AllocationFailed | export::ExportError::OutputTooLarge,
                )) => "Export exceeded bounded memory or output limits.".to_owned(),
                Err(export::ExportRequestError::Export(export::ExportError::IoFailure)) => {
                    "Export failed; existing files were preserved.".to_owned()
                }
                Err(export::ExportRequestError::Export(
                    export::ExportError::NoFormatsRequested,
                )) => "Select at least one export format before exporting.".to_owned(),
                Err(export::ExportRequestError::Export(
                    export::ExportError::IncompleteOutputSet,
                )) => "A requested export file was missing; no files were published.".to_owned(),
            }
        };
        self.request_redraw();
    }

    fn save_correction(&mut self) {
        if self.read_only_project.is_some() {
            self.correction_panel_status =
                "Corrections cannot be saved in the verified read-only project view".to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_correction.is_some() {
            self.correction_panel_status = "A correction save is already pending.".to_owned();
            self.request_redraw();
            return;
        }
        let Some(session) = self.correction_session.as_ref() else {
            self.correction_panel_status = "There is no stored projection to correct.".to_owned();
            self.request_redraw();
            return;
        };
        if session.editor().has_preedit() {
            self.correction_panel_status =
                "Finish or cancel the active IME composition before saving.".to_owned();
            self.request_redraw();
            return;
        }
        if !session.is_dirty() {
            self.correction_panel_status = "No correction draft to save.".to_owned();
            self.request_redraw();
            return;
        }
        let counter = self.next_correction_id;
        let Some(next_counter) = counter.checked_add(1) else {
            self.correction_panel_status =
                "Correction identifier capacity was exhausted.".to_owned();
            self.request_redraw();
            return;
        };
        let correction_id = format!("correction-{}-{counter}", self.active_session_id);
        let correction = match session.build_correction(&correction_id) {
            Ok(Some(correction)) => correction,
            Ok(None) => {
                self.correction_panel_status = "No correction draft to save.".to_owned();
                self.request_redraw();
                return;
            }
            Err(_) => {
                self.correction_panel_status =
                    "Correction draft is invalid or exceeds its limit.".to_owned();
                self.request_redraw();
                return;
            }
        };
        let Some(batch_id) = self.allocate_project_batch_id() else {
            self.correction_panel_status =
                "Project command identifier capacity was exhausted.".to_owned();
            self.request_redraw();
            return;
        };
        self.next_correction_id = next_counter;
        self.pending_correction = Some(PendingCorrectionWrite {
            batch_id,
            correction: Box::new(correction),
            enqueued: false,
        });
        self.retry_pending_correction();
    }

    fn retry_pending_correction(&mut self) {
        let Some(pending) = self.pending_correction.as_ref() else {
            return;
        };
        if pending.enqueued {
            return;
        }
        if self.deferred_capture_batch.is_some() {
            self.correction_panel_status =
                "Correction save is waiting for the earlier captured pen batch to commit."
                    .to_owned();
            self.request_redraw();
            return;
        }
        let batch_id = pending.batch_id;
        let correction = (*pending.correction).clone();
        let Some(writer) = self.project_writer.as_mut() else {
            self.pending_correction = None;
            if self.close_state == CloseState::AwaitingCorrectionSave {
                self.close_state = CloseState::Open;
                self.close_after_correction_ack = false;
            }
            self.correction_panel_status =
                "Project writer is unavailable; draft remains editable.".to_owned();
            self.request_redraw();
            return;
        };
        match writer.try_append_region_correction(
            batch_id,
            correction,
            self.app_clock_origin.elapsed().as_nanos(),
        ) {
            Ok(()) => {
                if let Some(pending) = self.pending_correction.as_mut() {
                    pending.enqueued = true;
                }
                self.correction_panel_status =
                    "Saving the correction; wait for it to finish.".to_owned();
            }
            Err(CorrectionQueueError::QueueFull(returned)) => {
                if let Some(pending) = self.pending_correction.as_mut() {
                    pending.correction = returned;
                    pending.enqueued = false;
                }
                self.correction_panel_status =
                    "Project writer busy; the correction is retained and will retry.".to_owned();
            }
            Err(CorrectionQueueError::WorkerStopped) => {
                self.pending_correction = None;
                if self.close_state == CloseState::AwaitingCorrectionSave {
                    self.close_state = CloseState::Open;
                    self.close_after_correction_ack = false;
                }
                self.correction_panel_status =
                    "Project writer stopped; the correction draft remains unsaved.".to_owned();
            }
        }
        self.request_redraw();
    }

    fn reset_correction_draft(&mut self) {
        if self.read_only_project.is_some() {
            self.correction_panel_status =
                "Corrections cannot be reset in the verified read-only project view".to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_correction.is_some() {
            self.correction_panel_status =
                "Reset is unavailable while a save is pending.".to_owned();
        } else if self
            .correction_session
            .as_ref()
            .is_some_and(|session| session.editor().has_preedit())
        {
            self.correction_panel_status =
                "Finish or explicitly cancel the active IME composition before Reset.".to_owned();
        } else if let Some(session) = self.correction_session.as_mut() {
            match session.reset() {
                Ok(()) => {
                    self.correction_panel_status =
                        "Reset staged; Save records it as a distinct history action.".to_owned();
                }
                Err(_) => self.correction_panel_status = "Reset could not be staged.".to_owned(),
            }
        } else {
            self.correction_panel_status = "There is no stored projection to reset.".to_owned();
        }
        self.request_redraw();
    }

    fn cancel_correction_draft(&mut self) {
        if self.read_only_project.is_some() {
            self.correction_panel_status =
                "Correction editing is disabled in the verified read-only project view".to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_correction.is_some() {
            self.correction_panel_status =
                "Cancel is unavailable while a save is pending.".to_owned();
        } else if let Some(session) = self.correction_session.as_mut() {
            session.cancel_ime_preedit();
            session.cancel();
            self.correction_panel_status =
                "Draft canceled; the saved correction or provider output is displayed.".to_owned();
        } else {
            self.correction_panel_status = "There is no correction draft to cancel.".to_owned();
        }
        self.request_redraw();
    }

    fn has_active_ime_preedit(&self) -> bool {
        self.correction_session
            .as_ref()
            .is_some_and(|session| session.editor().has_preedit())
            || self.provider_config_path_editor.has_preedit()
            || self.provider_id_editor.has_preedit()
            || self.export_path_editor.has_preedit()
    }

    fn discard_close_draft_and_preedit(&mut self) {
        if let Some(session) = self.correction_session.as_mut() {
            session.cancel_ime_preedit();
            session.cancel();
        }
        self.provider_config_path_editor.cancel_preedit();
        self.provider_id_editor.cancel_preedit();
        self.export_path_editor.cancel_preedit();
    }

    fn request_close(&mut self) {
        if self.close_state != CloseState::Open {
            self.correction_panel_status =
                "The requested correction save or project shutdown is still in progress."
                    .to_owned();
            self.request_redraw();
            return;
        }
        if self.pending_close_choice_resolution.is_some() {
            self.defer_close_resolution_until_input_is_saved();
            return;
        }
        match close_prompt_mode(self.modal_observer_is_permanently_poisoned()) {
            ClosePromptMode::PoisonedCloseRecovery => {
                self.request_poisoned_close_recovery();
                return;
            }
            ClosePromptMode::GuardedOwnedModal => {}
        }
        let capacity_close_recovery = self.capture_mode == CaptureMode::DirectWmPointer
            && self.project_capacity_recovery.is_some();
        if self.modal_native_observer.is_some() {
            self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
            self.correction_panel_status =
                "Release the pen; closing will continue after the current stroke ends.".to_owned();
            self.request_redraw();
            return;
        }
        let has_active_owner_contact = if capacity_close_recovery {
            self.direct_ui_pointer_owners
                .has_active_non_canvas_contact()
        } else {
            self.direct_ui_pointer_owners.has_active_contact()
        };
        if (self.direct_input_tracker.active_stroke_count() > 0 && !capacity_close_recovery)
            || self.canvas_tool_gesture_tracker.has_active_gesture()
            || has_active_owner_contact
            || self.canvas_selection_drag_start.is_some()
            || self.canvas_move_drag_start.is_some()
            || self.canvas_pan_drag_last.is_some()
        {
            self.correction_panel_status =
                "Finish the active pen or canvas gesture before closing; raw input remains in this project.".to_owned();
            self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
            self.request_redraw();
            return;
        }
        if self.has_active_ime_preedit() {
            self.correction_panel_status =
                "Finish or explicitly cancel the active IME composition before closing; it was not committed or discarded."
                    .to_owned();
            self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
            self.request_redraw();
            return;
        }
        let draft_is_dirty = self
            .correction_session
            .as_ref()
            .is_some_and(CorrectionSession::is_dirty);
        let has_preedit = false;
        let plan = if capacity_close_recovery {
            CloseRequestPlan::AskForChoice
        } else {
            close_request_plan(
                self.deferred_capture_batch.is_some(),
                self.pending_correction.is_some(),
                draft_is_dirty,
                has_preedit,
            )
        };
        match plan {
            CloseRequestPlan::WaitForCapturedBatch => {
                self.correction_panel_status =
                    "Saving captured pen data; try closing again when the save finishes."
                        .to_owned();
                self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
                self.request_redraw();
                return;
            }
            CloseRequestPlan::WaitForCorrectionWrite => {
                self.correction_panel_status =
                    "A correction save is still running. Close again after it finishes.".to_owned();
                self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
                self.request_redraw();
                return;
            }
            CloseRequestPlan::BeginShutdown => {
                self.begin_confirmed_shutdown();
                return;
            }
            CloseRequestPlan::AskForChoice => {}
        }

        let capacity_message;
        let message = if capacity_close_recovery {
            let recovery = self
                .project_capacity_recovery
                .as_ref()
                .expect("capacity close recovery was checked");
            capacity_message = if recovery.global_capacity_stop {
                format!(
                    "The project reached its {} limit. Earlier saved input remains; some recent pen input may not have been saved. Yes tries to save the correction and closes only after a real ACK; No discards only the text draft and closes this incomplete project; Cancel keeps it open.",
                    recovery.limit_label()
                )
            } else {
                format!(
                    "A raw capture record exceeded the journal line-size limit of {} bytes; capture stopped to preserve input order. Earlier saved input remains; some recent pen input may not have been saved. Yes tries to save the correction and closes only after a real ACK; No discards only the text draft and closes this incomplete project; Cancel keeps it open.",
                    journal::MAX_JOURNAL_LINE_BYTES
                )
            };
            capacity_message.as_str()
        } else {
            "Save the correction? Yes saves committed text, No discards the draft, and Cancel keeps the project open."
        };
        #[cfg(test)]
        let injected_capacity_choice = if capacity_close_recovery {
            self.project_capacity_close_choice_override.take()
        } else {
            None
        };
        #[cfg(not(test))]
        let injected_capacity_choice: Option<project_dialog::CloseChoice> = None;
        let close_choice_result = if let Some(choice) = injected_capacity_choice {
            self.owned_modal_preflight(true).map(|_| choice)
        } else if capacity_close_recovery {
            self.with_capacity_recovery_owned_modal(|owner| {
                project_dialog::ask_close_choice(owner, message)
            })
        } else {
            self.with_owned_modal(|owner| project_dialog::ask_close_choice(owner, message))
        };
        let close_choice = match close_choice_result {
            Ok(choice) => choice,
            Err(error) => {
                self.correction_panel_status = error.status().to_owned();
                if matches!(
                    error,
                    OwnedModalError::PendingCapture | OwnedModalError::ActiveInteraction
                ) {
                    self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
                }
                self.request_redraw();
                return;
            }
        };
        let resolution = resolve_close_choice(close_choice, draft_is_dirty, has_preedit);
        if self.modal_native_observer.is_some() && resolution != CloseChoiceResolution::Cancel {
            self.pending_close_choice_resolution = Some(resolution);
            self.correction_panel_status =
                "Waiting for the current pen stroke to finish before closing.".to_owned();
            self.request_redraw();
            return;
        }
        self.apply_close_choice_resolution(resolution);
    }

    fn request_poisoned_close_recovery(&mut self) {
        if self.project_incomplete_reason.is_none() {
            self.mark_project_incomplete(
                "pen capture stopped after an input safety check failed".to_owned(),
            );
        }
        self.poisoned_close_prompt_pending = true;
        self.modal_native_observer.take();
        self.correction_panel_status =
            "Pen capture stopped after an input safety failure. This project is incomplete; previously saved input is kept, but some recent input may be missing."
                .to_owned();
        self.request_redraw();
        self.advance_poisoned_close_recovery();
    }

    fn advance_poisoned_close_recovery(&mut self) {
        if !self.modal_observer_is_permanently_poisoned() {
            return;
        }
        let confirmed_resolution_is_pending = self.pending_close_choice_resolution.is_some();
        if !confirmed_resolution_is_pending
            && (!self.poisoned_close_prompt_pending || self.owned_dialog_open)
        {
            return;
        }
        self.modal_native_observer.take();
        if confirmed_resolution_is_pending {
            self.poisoned_close_prompt_pending = false;
            self.poisoned_close_recovery_active = true;
        }
        self.drain_project_writer_acks();
        self.retry_pending_correction();
        if self.deferred_capture_batch.is_some() {
            if self.project_writer.is_none() {
                self.correction_panel_status =
                    "The project writer is unavailable; queued pen data is held in memory and the project must stay open."
                        .to_owned();
                self.request_redraw();
                return;
            }
            self.try_send_deferred_capture_batch();
        }
        if self.project_writer_stopped_with_deferred_batch {
            self.correction_panel_status =
                "The project writer stopped; queued pen data is held in memory and the project must stay open."
                    .to_owned();
            self.request_redraw();
            return;
        }
        if !poisoned_close_prompt_ready(
            self.modal_observer_is_permanently_poisoned(),
            self.owned_dialog_open,
            self.deferred_capture_batch.is_some(),
            self.pending_correction.is_some(),
        ) {
            self.correction_panel_status =
                "Saving captured input before closing; this project remains incomplete.".to_owned();
            self.request_redraw();
            return;
        }
        if confirmed_resolution_is_pending {
            self.advance_pending_close_choice_resolution();
            return;
        }

        let has_dirty_correction = self
            .correction_session
            .as_ref()
            .is_some_and(CorrectionSession::is_dirty);
        let has_ime_preedit = self.has_active_ime_preedit();
        if !has_dirty_correction && !has_ime_preedit {
            self.poisoned_close_prompt_pending = false;
            self.poisoned_close_recovery_active = true;
            self.pending_close_choice_resolution = Some(CloseChoiceResolution::BeginShutdown);
            self.advance_pending_close_choice_resolution();
            return;
        }

        let injected_choice: Option<project_dialog::CloseChoice> = {
            #[cfg(test)]
            {
                self.poisoned_close_choice_override.take()
            }
            #[cfg(not(test))]
            {
                None
            }
        };
        let choice_result = if let Some(choice) = injected_choice {
            Ok(choice)
        } else {
            let Some(owner) = self
                .window
                .as_ref()
                .and_then(raw_window_hwnd)
                .map(|hwnd| hwnd as windows_sys::Win32::Foundation::HWND)
                .filter(|hwnd| *hwnd != 0)
            else {
                self.poisoned_close_prompt_pending = false;
                self.correction_panel_status =
                    "The project window is unavailable; the incomplete project remains open."
                        .to_owned();
                self.request_redraw();
                return;
            };

            // This path is reachable only after the permanent poison bit has
            // stopped capture; no later modal scope can re-enable it.
            let message = "Pen capture stopped after an input safety failure. This project is incomplete; previously saved pen input is kept, but some recent input may be missing. Save correction text, discard the text draft, or cancel to keep the project open.";
            with_owned_modal_flag(&mut self.owned_dialog_open, || {
                project_dialog::ask_close_choice(owner, message)
            })
        };
        let choice = match choice_result {
            Ok(choice) => choice,
            Err(error) => {
                self.poisoned_close_prompt_pending = false;
                self.correction_panel_status = error.status().to_owned();
                self.request_redraw();
                return;
            }
        };

        self.poisoned_close_prompt_pending = false;
        let resolution =
            resolve_poisoned_close_choice(choice, has_dirty_correction, has_ime_preedit);
        if resolution == CloseChoiceResolution::Cancel {
            self.poisoned_close_recovery_active = false;
            self.correction_panel_status =
                "The incomplete project remains open. Your correction draft and previously saved input were left unchanged; some recent input may be missing."
                    .to_owned();
            self.request_redraw();
            return;
        }
        self.poisoned_close_recovery_active = true;
        self.pending_close_choice_resolution = Some(resolution);
        self.advance_pending_close_choice_resolution();
    }

    fn close_has_active_contact(&self) -> bool {
        self.direct_input_tracker.active_stroke_count() > 0
            || self.canvas_tool_gesture_tracker.has_active_gesture()
            || self.direct_ui_pointer_owners.has_active_contact()
            || self.canvas_selection_drag_start.is_some()
            || self.canvas_move_drag_start.is_some()
            || self.canvas_pan_drag_last.is_some()
    }

    fn close_resolution_can_advance(&self) -> bool {
        if self.poisoned_close_recovery_active {
            return self.deferred_capture_batch.is_none() && self.pending_correction.is_none();
        }
        if self.modal_observer_is_permanently_poisoned() {
            return false;
        }
        if self.capture_mode == CaptureMode::DirectWmPointer
            && self.project_capacity_recovery.is_some()
        {
            return self.modal_native_observer.is_none()
                && !self.owned_dialog_open
                && !self.canvas_tool_gesture_tracker.has_active_gesture()
                && !self
                    .direct_ui_pointer_owners
                    .has_active_non_canvas_contact()
                && self.canvas_selection_drag_start.is_none()
                && self.canvas_move_drag_start.is_none()
                && self.canvas_pan_drag_last.is_none()
                && self.deferred_capture_batch.is_none()
                && self.pending_correction.is_none();
        }
        let has_active_contact = self.close_has_active_contact();
        let state = self.probe_state.borrow();
        close_resolution_transition_ready(
            &self.pending_record_cursor,
            state.pending_records().len(),
            state.pending_record_observation_sequences().len(),
            state.pending_record_modal_ownership().len(),
            self.deferred_capture_batch.is_some(),
            has_active_contact,
        )
    }

    fn defer_close_resolution_until_input_is_saved(&mut self) {
        self.correction_panel_status = if self.modal_observer_is_permanently_poisoned() {
            "Pen input could not be checked safely; keep the project open and restart the app."
                .to_owned()
        } else if self.close_has_active_contact() {
            "Release the pen or finish the current gesture; closing will continue afterward."
                .to_owned()
        } else {
            "Saving captured input before closing.".to_owned()
        };
        self.request_redraw();
    }

    fn advance_pending_close_choice_resolution(&mut self) {
        if self.modal_native_observer.is_some() {
            return;
        }
        let Some(resolution) = self.pending_close_choice_resolution else {
            return;
        };
        if resolution != CloseChoiceResolution::Cancel && !self.close_resolution_can_advance() {
            self.defer_close_resolution_until_input_is_saved();
            return;
        }
        self.pending_close_choice_resolution = None;
        self.apply_close_choice_resolution(resolution);
    }

    fn apply_close_choice_resolution(&mut self, resolution: CloseChoiceResolution) {
        if resolution != CloseChoiceResolution::Cancel && !self.close_resolution_can_advance() {
            self.pending_close_choice_resolution = Some(resolution);
            self.defer_close_resolution_until_input_is_saved();
            return;
        }
        let stopped_direct_capacity_save = resolution == CloseChoiceResolution::Save
            && self.capture_mode == CaptureMode::DirectWmPointer
            && self.project_capacity_recovery.is_some();
        if resolution != CloseChoiceResolution::Cancel && !stopped_direct_capacity_save {
            // Keep probe rows available while a capacity recovery Save is only
            // being attempted. If the correction is rejected by the permanent
            // cap, the app stays open and the user can still inspect/copy/retry.
            let _ = self.flush_pending_records();
        }
        match resolution {
            CloseChoiceResolution::Cancel => return,
            CloseChoiceResolution::RequireImeResolution => {
                self.correction_panel_status =
                    "Finish or cancel the active IME composition before saving. It was not committed or discarded.".to_owned();
                self.request_redraw();
                return;
            }
            CloseChoiceResolution::Save => {
                self.close_after_correction_ack = true;
                self.pause_input_for_close();
                if self.poisoned_close_recovery_active && self.deferred_capture_batch.is_some() {
                    self.pending_close_choice_resolution = Some(CloseChoiceResolution::Save);
                    self.correction_panel_status =
                        "Saving captured input before saving the correction.".to_owned();
                    self.request_redraw();
                    return;
                }
                self.save_correction();
                if self.pending_correction.is_none() {
                    self.close_state = CloseState::Open;
                    self.close_after_correction_ack = false;
                }
                self.request_redraw();
                return;
            }
            CloseChoiceResolution::Discard => self.discard_close_draft_and_preedit(),
            CloseChoiceResolution::BeginShutdown => {
                self.begin_confirmed_shutdown();
                return;
            }
        }
        self.begin_confirmed_shutdown();
    }

    fn pause_input_for_close(&mut self) {
        if self.close_state == CloseState::Open {
            self.process_pending_project_capture();
        }
        self.close_state = CloseState::AwaitingCorrectionSave;
        self.cancel_export();
        self.cancel_convert("Convert canceled when the project is closing".to_owned());
        if let Some(worker) = self.provider_worker.as_ref() {
            worker.cancel();
        }
        self.interrupt_active_canvas_strokes(StrokeInterruptionReason::ProcessEndedWithoutPenUp);
        self.canvas_tool_gesture_tracker.cancel_all();
        self.correction_panel_status =
            "Saving the correction; the project remains open until the save finishes.".to_owned();
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn begin_confirmed_shutdown(&mut self) {
        if self.close_state == CloseState::Draining
            || self.close_state == CloseState::FinishingProject
            || self.close_state == CloseState::Complete
        {
            return;
        }
        if self.modal_native_observer.is_some() {
            self.defer_owned_modal_request(DeferredOwnedModalRequest::CloseChoice);
            self.correction_panel_status =
                "Release the pen; closing will continue after the current stroke ends.".to_owned();
            self.request_redraw();
            return;
        }
        if self.close_state == CloseState::Open {
            self.process_pending_project_capture();
            if !self.close_resolution_can_advance() {
                self.pending_close_choice_resolution = Some(CloseChoiceResolution::BeginShutdown);
                self.defer_close_resolution_until_input_is_saved();
                return;
            }
        }
        self.close_state = CloseState::Draining;
        self.close_after_correction_ack = false;
        self.cancel_export();
        self.cancel_convert("Convert canceled when the project closed".to_owned());
        if let Some(worker) = self.provider_worker.as_ref() {
            worker.cancel();
        }
        self.interrupt_active_canvas_strokes(StrokeInterruptionReason::ProcessEndedWithoutPenUp);
        self.canvas_tool_gesture_tracker.cancel_all();
        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(false);
            window.set_visible(false);
        }
        self.record_application_lifecycle(
            LifecycleEventKind::WindowCloseRequested,
            None,
            None,
            None,
            None,
        );
        self.canvas_status =
            "Closing after confirmed save/discard; durable project writes are draining.".to_owned();
        self.request_redraw();
    }

    fn copy_focused_text(&mut self) {
        let Some(hwnd) = self.window.as_ref().and_then(raw_window_hwnd) else {
            self.correction_panel_status = "Clipboard is unavailable for this window.".to_owned();
            return;
        };
        let readonly_correction_copy_is_current = self.correction_focus
            != CorrectionPaneFocus::CorrectionEditor
            || self.correction_session.as_ref().is_some_and(|session| {
                !session.is_dirty()
                    && !session.is_cancelled()
                    && self.read_only_correction_matches_selection(session)
            });
        let text = if self.read_only_project.is_some() && !readonly_correction_copy_is_current {
            None
        } else {
            self.focused_selected_text()
                .or_else(|| self.focused_text())
                .map(str::to_owned)
                .or_else(|| {
                    self.correction_session.as_ref().and_then(|session| {
                        if self.read_only_project.is_some() {
                            if session.is_dirty() || session.is_cancelled() {
                                None
                            } else {
                                session.effective_text().map(str::to_owned)
                            }
                        } else if session.is_cancelled() {
                            Some(session.text().to_owned())
                        } else {
                            session.effective_text().map(str::to_owned)
                        }
                    })
                })
        };
        let Some(text) = text else {
            self.correction_panel_status = "There is no text to copy.".to_owned();
            self.request_redraw();
            return;
        };
        self.correction_panel_status = match windows_clipboard::copy_unicode_text(hwnd, &text) {
            Ok(()) => "Text copied to the Windows clipboard.".to_owned(),
            Err(_) => "Clipboard copy failed; the draft remains local.".to_owned(),
        };
        self.request_redraw();
    }

    fn copy_correction_text(&mut self) {
        let Some(hwnd) = self.window.as_ref().and_then(raw_window_hwnd) else {
            self.correction_panel_status = "Clipboard is unavailable for this window.".to_owned();
            self.request_redraw();
            return;
        };
        let text = self.read_only_correction_copy_payload();
        let Some(text) = text else {
            self.correction_panel_status = "There is no correction text to copy.".to_owned();
            self.request_redraw();
            return;
        };
        self.correction_panel_status = match windows_clipboard::copy_unicode_text(hwnd, &text) {
            Ok(()) => "Correction text copied to the Windows clipboard.".to_owned(),
            Err(_) => "Clipboard copy failed; the draft remains local.".to_owned(),
        };
        self.request_redraw();
    }

    fn read_only_correction_matches_selection(&self, session: &CorrectionSession) -> bool {
        let Ok(selected_strokes) = self.canvas_scene.selected_targets() else {
            return false;
        };
        export::selected_strokes_match_binding(
            &selected_strokes,
            &session.projection().ink.selected_strokes,
        )
    }

    fn read_only_correction_copy_payload(&self) -> Option<String> {
        let session = self.correction_session.as_ref()?;
        if self.read_only_project.is_some()
            && (session.is_dirty()
                || session.is_cancelled()
                || !self.read_only_correction_matches_selection(session))
        {
            return None;
        }
        if let Some(selected) = session.selected_text() {
            Some(selected.to_owned())
        } else if self.read_only_project.is_none() && (session.is_dirty() || session.is_cancelled())
        {
            Some(session.text().to_owned())
        } else {
            session.effective_text().map(str::to_owned)
        }
    }

    fn paste_focused_text(&mut self) {
        let Some(hwnd) = self.window.as_ref().and_then(raw_window_hwnd) else {
            self.correction_panel_status = "Clipboard is unavailable for this window.".to_owned();
            self.request_redraw();
            return;
        };
        match windows_clipboard::read_unicode_text(hwnd) {
            Ok(Some(text)) => self.focused_insert_text(&text),
            Ok(None) => self.correction_panel_status = "Clipboard has no Unicode text.".to_owned(),
            Err(_) => {
                self.correction_panel_status =
                    "Clipboard paste failed; no text was inserted.".to_owned()
            }
        }
        self.request_redraw();
    }

    fn submit_project_edit(&mut self, command: EditCommand, label: &str) {
        if self.read_only_project.is_some() {
            self.correction_panel_status =
                format!("{label} is unavailable in the verified read-only project view");
            self.request_redraw();
            return;
        }
        let Some(batch_id) = self.allocate_project_batch_id() else {
            self.mark_project_incomplete("project command identifier exhausted".to_owned());
            return;
        };
        let Some(writer) = self.project_writer.as_mut() else {
            self.canvas_status = format!("{label} was not queued: project writer is unavailable");
            return;
        };
        match writer.try_edit_action(
            batch_id,
            self.app_clock_origin.elapsed().as_nanos(),
            command,
        ) {
            Ok(()) => self.canvas_status = format!("{label} queued for durable project save"),
            Err(ProjectQueueError::QueueFull) => {
                self.canvas_status = format!("{label} not queued: project writer is busy; retry")
            }
            Err(ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. }) => {
                self.mark_project_incomplete(format!("{label} not queued: project writer stopped"))
            }
            Err(ProjectQueueError::Backpressure { .. }) => {
                self.canvas_status = format!("{label} not queued: project writer is busy; retry")
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn submit_project_undo_redo(&mut self, redo: bool, label: &str) {
        if self.read_only_project.is_some() {
            self.correction_panel_status =
                format!("{label} is unavailable in the verified read-only project view");
            self.request_redraw();
            return;
        }
        let Some(batch_id) = self.allocate_project_batch_id() else {
            self.mark_project_incomplete("project command identifier exhausted".to_owned());
            return;
        };
        let Some(writer) = self.project_writer.as_mut() else {
            self.canvas_status = format!("{label} was not queued: project writer is unavailable");
            return;
        };
        let app_arrival_elapsed_ns = self.app_clock_origin.elapsed().as_nanos();
        let result = if redo {
            writer.try_redo(batch_id, app_arrival_elapsed_ns)
        } else {
            writer.try_undo(batch_id, app_arrival_elapsed_ns)
        };
        match result {
            Ok(()) => self.canvas_status = format!("{label} queued for durable project save"),
            Err(ProjectQueueError::QueueFull) => {
                self.canvas_status = format!("{label} not queued: project writer is busy; retry")
            }
            Err(ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. }) => {
                self.mark_project_incomplete(format!("{label} not queued: project writer stopped"))
            }
            Err(ProjectQueueError::Backpressure { .. }) => {
                self.canvas_status = format!("{label} not queued: project writer is busy; retry")
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn apply_canvas_tool_intents(&mut self, intents: Vec<CanvasToolIntent>) {
        for intent in intents {
            match intent {
                CanvasToolIntent::SelectTarget(target) => {
                    if let Err(error) = self.canvas_scene.select_target(target) {
                        self.canvas_status = format!("Pen selection failed: {error:?}");
                    } else {
                        self.note_convert_view_change();
                        self.canvas_status = format!(
                            "Selected {} stroke(s)",
                            self.canvas_scene
                                .selected_targets()
                                .map_or(0, |targets| targets.len())
                        );
                    }
                }
                CanvasToolIntent::SelectRegion(rect) => {
                    if let Err(error) = self.canvas_scene.select_region(self.canvas_viewport, rect)
                    {
                        self.canvas_status = format!("Pen region selection failed: {error:?}");
                    } else {
                        self.note_convert_view_change();
                        self.canvas_status = format!(
                            "Selected {} stroke(s)",
                            self.canvas_scene
                                .selected_targets()
                                .map_or(0, |targets| targets.len())
                        );
                    }
                }
                CanvasToolIntent::Edit(command) => {
                    if self.read_only_project.is_some() {
                        self.canvas_status =
                            "Edits are unavailable in the verified read-only project view"
                                .to_owned();
                        continue;
                    }
                    let label = match &command {
                        EditCommand::Tombstone { .. } => "Pen eraser",
                        EditCommand::Move { .. } => "Pen move",
                        _ => "Pen canvas edit",
                    };
                    self.submit_project_edit(command, label);
                }
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn queue_selected_move_from_view(&mut self, delta_client_x: f64, delta_client_y: f64) {
        if self.read_only_project.is_some() {
            self.canvas_status =
                "Move is unavailable in the verified read-only project view".to_owned();
            self.request_redraw();
            return;
        }
        let targets = match self.canvas_scene.selected_targets() {
            Ok(targets) => targets,
            Err(error) => {
                self.canvas_status = format!("Move selection failed: {error:?}");
                return;
            }
        };
        let [target] = targets.as_slice() else {
            self.canvas_status = if targets.is_empty() {
                "Select one stroke before moving it".to_owned()
            } else {
                "Move currently supports one selected stroke at a time".to_owned()
            };
            return;
        };
        let (delta_x_raw, delta_y_raw) = match self.canvas_scene.raw_move_delta_from_view_drag(
            target,
            self.canvas_viewport,
            delta_client_x,
            delta_client_y,
        ) {
            Ok(delta) => delta,
            Err(error) => {
                self.canvas_status = format!("Move rejected: {error:?}");
                return;
            }
        };
        self.submit_project_edit(
            EditCommand::Move {
                target: target.clone(),
                delta_x_raw,
                delta_y_raw,
                coordinate_space: "windows-screen-coordinates".to_owned(),
                units: "screen-pixel".to_owned(),
            },
            "Move",
        );
    }

    fn handle_canvas_key(&mut self, event: &winit::event::KeyEvent) {
        if event.state != ElementState::Pressed || event.repeat {
            return;
        }
        match event.physical_key {
            PhysicalKey::Code(KeyCode::F1) => self.set_canvas_tool(CanvasTool::Pen),
            PhysicalKey::Code(KeyCode::F2) => self.set_canvas_tool(CanvasTool::Eraser),
            PhysicalKey::Code(KeyCode::F3) => self.set_canvas_tool(CanvasTool::Select),
            PhysicalKey::Code(KeyCode::KeyZ) if self.canvas_modifiers.control_key() => {
                self.submit_project_undo_redo(false, "Undo")
            }
            PhysicalKey::Code(KeyCode::KeyY) if self.canvas_modifiers.control_key() => {
                self.submit_project_undo_redo(true, "Redo")
            }
            PhysicalKey::Code(KeyCode::F5) => self.submit_project_undo_redo(false, "Undo"),
            PhysicalKey::Code(KeyCode::F6) => self.submit_project_undo_redo(true, "Redo"),
            PhysicalKey::Code(KeyCode::ArrowLeft) => self.queue_selected_move_from_view(-10.0, 0.0),
            PhysicalKey::Code(KeyCode::ArrowRight) => self.queue_selected_move_from_view(10.0, 0.0),
            PhysicalKey::Code(KeyCode::ArrowUp) => self.queue_selected_move_from_view(0.0, -10.0),
            PhysicalKey::Code(KeyCode::ArrowDown) => self.queue_selected_move_from_view(0.0, 10.0),
            PhysicalKey::Code(KeyCode::F4) | PhysicalKey::Code(KeyCode::Enter) => {
                self.start_or_cancel_convert();
            }
            PhysicalKey::Code(KeyCode::Escape) => {
                self.cancel_convert("Convert canceled by the user".to_owned());
            }
            PhysicalKey::Code(KeyCode::Delete | KeyCode::Backspace) => {
                match self.canvas_scene.tombstone_selected_command() {
                    Ok(Some(command)) => {
                        self.submit_project_edit(command, "Erase");
                    }
                    Ok(None) => self.canvas_status = "No strokes are selected".to_owned(),
                    Err(error) => self.canvas_status = format!("Erase selection failed: {error:?}"),
                }
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn handle_canvas_mouse_button(&mut self, button: MouseButton, state: ElementState) {
        if matches!(button, MouseButton::Middle | MouseButton::Right) {
            if state == ElementState::Pressed {
                self.canvas_pan_drag_last = self.canvas_cursor_client;
            } else {
                self.canvas_pan_drag_last = None;
            }
            return;
        }
        if button != MouseButton::Left {
            return;
        }
        let Some(cursor) = self.canvas_cursor_client else {
            return;
        };
        match (self.canvas_scene.tool(), state) {
            (CanvasTool::Select, ElementState::Pressed) => {
                match self
                    .canvas_scene
                    .hit_test(self.canvas_viewport, cursor.0, cursor.1, 10.0)
                {
                    Ok(Some(target)) => {
                        let was_selected = self
                            .canvas_scene
                            .selected_targets()
                            .is_ok_and(|targets| targets.len() == 1 && targets[0] == target);
                        if !was_selected && self.canvas_scene.select_target(Some(target)).is_ok() {
                            self.note_convert_view_change();
                        }
                        self.canvas_move_drag_start = Some(cursor);
                        self.canvas_selection_drag_start = None;
                        self.canvas_scene.set_selection_rect(None);
                    }
                    Ok(None) => {
                        if self.canvas_scene.select_target(None).is_ok() {
                            self.note_convert_view_change();
                        }
                        self.canvas_move_drag_start = None;
                        self.canvas_selection_drag_start = Some(cursor);
                        self.canvas_scene
                            .set_selection_rect(CanvasRect::normalized(cursor, cursor).ok());
                    }
                    Err(error) => {
                        self.canvas_status = format!("Selection hit test failed: {error:?}")
                    }
                }
            }
            (CanvasTool::Select, ElementState::Released) => {
                if let Some(start) = self.canvas_move_drag_start.take() {
                    let delta_x = cursor.0 - start.0;
                    let delta_y = cursor.1 - start.1;
                    if delta_x != 0.0 || delta_y != 0.0 {
                        self.queue_selected_move_from_view(delta_x, delta_y);
                    }
                } else if let Some(start) = self.canvas_selection_drag_start.take() {
                    match CanvasRect::normalized(start, cursor).and_then(|rect| {
                        self.canvas_scene
                            .select_region(self.canvas_viewport, rect)
                            .map(|()| rect)
                    }) {
                        Ok(_) => {
                            self.note_convert_view_change();
                            self.canvas_status = format!(
                                "Selected {} stroke(s)",
                                self.canvas_scene
                                    .selected_targets()
                                    .map_or(0, |targets| targets.len())
                            )
                        }
                        Err(error) => self.canvas_status = format!("Selection failed: {error:?}"),
                    }
                }
                self.canvas_scene.set_selection_rect(None);
            }
            (CanvasTool::Eraser, ElementState::Pressed) => {
                match self
                    .canvas_scene
                    .hit_test(self.canvas_viewport, cursor.0, cursor.1, 10.0)
                {
                    Ok(target) => {
                        let count = usize::from(target.is_some());
                        if let Err(error) = self.canvas_scene.select_target(target) {
                            self.canvas_status = format!("Eraser selection failed: {error:?}");
                        } else {
                            self.note_convert_view_change();
                            self.canvas_status = if count == 1 {
                                "Stroke selected; press Delete to append an erase action".to_owned()
                            } else {
                                "No stroke found under eraser".to_owned()
                            };
                        }
                    }
                    Err(error) => self.canvas_status = format!("Eraser hit test failed: {error:?}"),
                }
            }
            (CanvasTool::Pen, ElementState::Pressed) => {
                self.canvas_status =
                    "Mouse drawing disabled; no pen-to-mouse fallback is used".to_owned();
            }
            _ => {}
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn update_canvas_pan_drag(&mut self, cursor: (f64, f64)) {
        let Some(last) = self.canvas_pan_drag_last else {
            return;
        };
        if cursor != last {
            self.interrupt_active_canvas_strokes(
                StrokeInterruptionReason::CanvasViewTransformChanged,
            );
        }
        if let Err(error) = self
            .canvas_viewport
            .pan_by(cursor.0 - last.0, cursor.1 - last.1)
        {
            self.canvas_status = format!("Pan failed: {error:?}");
        } else if cursor != last {
            self.note_convert_view_change();
        }
        self.canvas_pan_drag_last = Some(cursor);
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn record_application_lifecycle(
        &self,
        kind: LifecycleEventKind,
        device_id_debug: Option<String>,
        wait_start_elapsed_ns: Option<u128>,
        requested_resume_elapsed_ns: Option<u128>,
        wake_lateness_ns: Option<u128>,
    ) {
        self.probe_state
            .borrow_mut()
            .record(ProbeRecord::Lifecycle(LifecycleEventRecord {
                source: CaptureSource::ApplicationLifecycle,
                kind,
                app_observed_elapsed_ns: self.app_clock_origin.elapsed().as_nanos(),
                message_id_raw: None,
                message_hwnd_raw_session_scoped: self.window.as_ref().and_then(raw_window_hwnd),
                wparam_raw: None,
                lparam_raw: None,
                native_message_time_ms_raw: None,
                pointer_id_raw: None,
                winit_device_id_debug: device_id_debug,
                event_loop_wait_start_elapsed_ns: wait_start_elapsed_ns,
                event_loop_requested_resume_elapsed_ns: requested_resume_elapsed_ns,
                event_loop_wake_lateness_ns: wake_lateness_ns,
                controlled_stall_duration_ns: None,
                issue_debug: None,
            }));
    }

    fn record_controlled_stall(&self, kind: LifecycleEventKind, duration_ns: u128) {
        self.probe_state
            .borrow_mut()
            .record(ProbeRecord::Lifecycle(LifecycleEventRecord {
                source: CaptureSource::ApplicationLifecycle,
                kind,
                app_observed_elapsed_ns: self.app_clock_origin.elapsed().as_nanos(),
                message_id_raw: None,
                message_hwnd_raw_session_scoped: self.window.as_ref().and_then(raw_window_hwnd),
                wparam_raw: None,
                lparam_raw: None,
                native_message_time_ms_raw: None,
                pointer_id_raw: None,
                winit_device_id_debug: None,
                event_loop_wait_start_elapsed_ns: None,
                event_loop_requested_resume_elapsed_ns: None,
                event_loop_wake_lateness_ns: None,
                controlled_stall_duration_ns: Some(duration_ns),
                issue_debug: None,
            }));
    }

    fn record_lifecycle_issue(&self, kind: LifecycleEventKind, issue_debug: String) {
        self.probe_state
            .borrow_mut()
            .record(ProbeRecord::Lifecycle(LifecycleEventRecord {
                source: CaptureSource::ApplicationLifecycle,
                kind,
                app_observed_elapsed_ns: self.app_clock_origin.elapsed().as_nanos(),
                message_id_raw: None,
                message_hwnd_raw_session_scoped: self.window.as_ref().and_then(raw_window_hwnd),
                wparam_raw: None,
                lparam_raw: None,
                native_message_time_ms_raw: None,
                pointer_id_raw: None,
                winit_device_id_debug: None,
                event_loop_wait_start_elapsed_ns: None,
                event_loop_requested_resume_elapsed_ns: None,
                event_loop_wake_lateness_ns: None,
                controlled_stall_duration_ns: None,
                issue_debug: Some(issue_debug),
            }));
    }

    fn run_controlled_stall_if_requested(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let Some(requested_ms) = self.controlled_stall.take_armed_once() else {
            return true;
        };
        let requested_ns = u128::from(requested_ms).saturating_mul(1_000_000);
        self.record_controlled_stall(LifecycleEventKind::ControlledStallStart, requested_ns);
        if !self.flush_pending_records() {
            self.stop_wintab_after_output_failure();
            event_loop.exit();
            return false;
        }
        let stall_start = Instant::now();
        std::thread::sleep(Duration::from_millis(requested_ms));
        let actual_ns = stall_start.elapsed().as_nanos();
        self.record_controlled_stall(LifecycleEventKind::ControlledStallEnd, actual_ns);
        true
    }

    fn flush_pending_records(&mut self) -> bool {
        if !modal_canonical_capture_permitted(self.owned_dialog_open) {
            return true;
        }
        if self.session_writer_failed {
            self.clear_pending_diagnostic_records();
            return true;
        }
        if self.session_writer.is_none() {
            self.note_diagnostics_failure(
                SessionOutputStage::CreateFile,
                "diagnostic TSV is unavailable; canonical project capture continues",
            );
            return true;
        }
        let result = {
            let state = self.probe_state.borrow();
            self.session_writer
                .as_mut()
                .expect("diagnostic writer presence checked")
                .write_records(state.pending_records())
        };
        match result {
            Ok(()) => {
                self.probe_state
                    .borrow_mut()
                    .clear_pending_records_after_write();
                self.pending_record_cursor.reset_after_buffer_clear();
                true
            }
            Err(error) => {
                let message = format!(
                    "diagnostic TSV failed at {:?}; canonical project capture continues",
                    error.stage
                );
                self.note_diagnostics_failure(error.stage, &message);
                true
            }
        }
    }

    fn clear_pending_diagnostic_records(&mut self) {
        self.probe_state
            .borrow_mut()
            .clear_pending_records_after_write();
        self.pending_record_cursor.reset_after_buffer_clear();
    }

    fn note_diagnostics_failure(&mut self, stage: SessionOutputStage, message: &str) {
        if self.diagnostics_status.is_none() {
            self.diagnostics_status = Some(message.to_owned());
            self.probe_state
                .borrow_mut()
                .record_session_output_failure(stage);
            eprintln!("DIAGNOSTICS INCOMPLETE: {message}");
            if let Some(window) = self.window.as_ref() {
                window.request_redraw();
            }
        }
        self.session_writer_failed = true;
        self.clear_pending_diagnostic_records();
    }

    fn write_runtime_metadata(&mut self) -> bool {
        if self.session_writer_failed {
            return true;
        }
        if self.session_writer.is_none() {
            self.note_diagnostics_failure(
                SessionOutputStage::CreateFile,
                "diagnostic TSV is unavailable; canonical project capture continues",
            );
            return true;
        }
        let summary = self.probe_state.borrow().summary();
        let wintab = self.wintab.borrow();
        let wintab_status = wintab.status();
        let context_config = wintab.context_config_snapshot();
        let entries = [
            ("qpc_frequency_hz", opt_text(summary.qpc_frequency_hz)),
            (
                "qpc_frequency_issue",
                debug_opt_text(summary.qpc_frequency_issue),
            ),
            ("wintab_status_latest", format!("{wintab_status:?}")),
            (
                "wintab_packet_time_mode",
                debug_opt_text(summary.wintab_packet_time_mode),
            ),
            (
                "wintab_packet_data_mask_raw",
                opt_text(summary.wintab_configured_packet_data_raw),
            ),
            (
                "wintab_packet_mode_raw",
                opt_text(summary.wintab_configured_packet_mode_raw),
            ),
            (
                "wintab_queue_capacity_raw",
                opt_text(summary.wintab_queue_capacity_raw),
            ),
            (
                "wintab_context_config_latest_raw",
                debug_opt_text(context_config),
            ),
            (
                "retained_valid_direct_pen_samples",
                summary.valid_direct_pen_samples.to_string(),
            ),
            (
                "retained_validation_anomaly_samples",
                summary.validation_anomaly_samples.to_string(),
            ),
        ];
        drop(wintab);
        let result = {
            let writer = self
                .session_writer
                .as_mut()
                .expect("diagnostic writer presence checked");
            entries
                .iter()
                .try_for_each(|(key, value)| writer.write_metadata(key, value))
        };
        match result {
            Ok(()) => true,
            Err(error) => {
                let message = format!(
                    "diagnostic TSV metadata failed at {:?}; canonical project capture continues",
                    error.stage
                );
                self.note_diagnostics_failure(error.stage, &message);
                true
            }
        }
    }

    fn record_public_window_event(&self, event: &WindowEvent) {
        let Some(window) = &self.window else {
            return;
        };
        let window_hwnd_raw_session_scoped = raw_window_hwnd(window);
        let app_observed_elapsed_ns = self.app_clock_origin.elapsed().as_nanos();
        let mut state = self.probe_state.borrow_mut();

        let event_fields = match event {
            WindowEvent::Touch(touch) => {
                let native =
                    state.public_touch_native_metadata(window_hwnd_raw_session_scoped, touch.id);
                Some((
                    PublicEventCapability::TouchPhasePositionForce,
                    native.message_association,
                    PublicWinitEventData::Touch {
                        winit_device_id: touch.device_id,
                        public_touch_id: touch.id,
                        phase: touch.phase,
                        x_physical_px: touch.location.x,
                        y_physical_px: touch.location.y,
                        public_winit_force: touch.force,
                        native_pointer_type_raw: native.native_pointer_type_raw,
                        pointer_type_error_raw: native.pointer_type_error_raw,
                        pen_classification: native.pen_classification,
                        native_timestamp_raw: None,
                        tilt: None,
                    },
                ))
            }
            WindowEvent::CursorMoved {
                device_id,
                position,
            } => Some((
                PublicEventCapability::CursorPosition,
                None,
                PublicWinitEventData::CursorMoved {
                    winit_device_id: *device_id,
                    x_physical_px: position.x,
                    y_physical_px: position.y,
                    native_timestamp_raw: None,
                },
            )),
            WindowEvent::MouseInput {
                device_id,
                state: button_state,
                button,
            } => Some((
                PublicEventCapability::MouseButton,
                None,
                PublicWinitEventData::MouseInput {
                    winit_device_id: *device_id,
                    state: *button_state,
                    button: *button,
                    native_timestamp_raw: None,
                },
            )),
            _ => None,
        };

        if let Some((capability, message_association, data)) = event_fields {
            let public_event_sequence = state.next_public_event_sequence();
            state.record(ProbeRecord::PublicWinitEvent(PublicWinitEventRecord {
                source: CaptureSource::PublicWinitWindowEvent,
                capability,
                public_event_sequence,
                app_observed_elapsed_ns,
                window_hwnd_raw_session_scoped,
                message_association,
                data,
            }));
            if self.capture_mode == CaptureMode::Wintab && !state.can_capture() {
                self.wintab
                    .borrow_mut()
                    .request_close_after_storage_limit(&mut state);
            }
        }
    }

    fn drain_wintab_control_notifications(&mut self) {
        loop {
            let notification = self
                .wintab_control_observer
                .as_ref()
                .and_then(WintabControlObserver::pop_pending);
            let Some(notification) = notification else {
                break;
            };
            let mut state = self.probe_state.borrow_mut();
            self.wintab
                .borrow_mut()
                .handle_control_notification(notification, &mut state);
        }

        let Some(observer) = self.wintab_control_observer.as_ref() else {
            return;
        };
        let hwnd = observer.hwnd_raw();
        let diagnostics = observer.take_diagnostics();
        if diagnostics.dropped_messages > 0 || diagnostics.callback_panics > 0 {
            let mut state = self.probe_state.borrow_mut();
            self.wintab
                .borrow_mut()
                .report_control_observer_diagnostics(hwnd, diagnostics, &mut state);
        }
        if let Some(observer) = self.wintab_control_observer.as_ref() {
            observer.clear_pending_if_idle(self.wintab.borrow().control_state_valid());
        }
    }

    fn process_durable_capture_records(&mut self, records: &[JournalRecord]) {
        for record in records {
            match &record.event {
                JournalEvent::StrokeInterrupted { target, reason, .. } => {
                    self.canvas_scene.discard_preview_stroke(target);
                    self.canvas_status =
                        format!("Stroke interrupted: {reason:?}; raw samples retained");
                }
                JournalEvent::EditAction {
                    command:
                        EditCommand::StrokeVisibility {
                            targets,
                            visible: true,
                        },
                    ..
                } => self.promote_committed_previews(targets),
                _ => {}
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn promote_committed_previews(&mut self, targets: &[journal::StrokeRef]) {
        for target in targets {
            if let Err(error) = self.canvas_scene.promote_preview_stroke(target) {
                self.project_incomplete_reason =
                    Some(format!("canvas commit projection error: {error:?}"));
                self.canvas_status = format!("CAPTURE INCOMPLETE: {error:?}");
            }
        }
    }

    fn drain_project_writer_acks(&mut self) {
        let Some(project_writer) = self.project_writer.as_mut() else {
            return;
        };
        let acknowledgements = project_writer.drain_acks();
        for acknowledgement in acknowledgements {
            match acknowledgement {
                ProjectWriterAck::CaptureCommitted { records, .. } => {
                    self.process_durable_capture_records(&records);
                }
                ProjectWriterAck::CaptureFailed {
                    batch_id,
                    records,
                    unwritten_events,
                    storage_limit: Some(limit),
                    writer_poisoned: false,
                    error: _,
                } => {
                    self.process_durable_capture_records(&records);
                    if limit.is_global_capacity() {
                        self.enter_project_capacity_recovery(batch_id, unwritten_events, limit);
                    } else if limit == JournalStorageLimit::LineBytes {
                        self.enter_project_line_capture_recovery(batch_id, unwritten_events);
                    }
                }
                ProjectWriterAck::CaptureFailed {
                    records,
                    batch_id,
                    unwritten_events,
                    error,
                    ..
                } => {
                    self.process_durable_capture_records(&records);
                    self.retain_unwritten_capture_batch(batch_id, unwritten_events);
                    self.mark_project_incomplete(format!("project capture write failed: {error}"));
                }
                ProjectWriterAck::EditCommitted {
                    record, projection, ..
                } => {
                    if let JournalEvent::EditAction {
                        command:
                            EditCommand::StrokeVisibility {
                                targets,
                                visible: true,
                            },
                        ..
                    } = &record.event
                    {
                        self.promote_committed_previews(targets);
                    }
                    if let Err(error) = self.canvas_scene.refresh_from_journal(&projection) {
                        self.mark_project_incomplete(format!(
                            "canvas projection refresh failed: {error:?}"
                        ));
                    } else {
                        self.note_convert_view_change();
                    }
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                }
                ProjectWriterAck::EditFailed {
                    error,
                    writer_poisoned,
                    storage_limit,
                    ..
                } => {
                    if let Some(limit) =
                        storage_limit.filter(|limit| !writer_poisoned && limit.is_global_capacity())
                    {
                        self.enter_project_capacity_recovery(0, Vec::new(), limit);
                    } else if writer_poisoned {
                        self.mark_project_incomplete(
                            "project journal synchronization failed while saving an edit"
                                .to_owned(),
                        );
                    }
                    match storage_limit {
                        Some(JournalStorageLimit::LineBytes) => {
                            self.correction_panel_status = format!(
                                "Edit was not committed because one journal record exceeds the line-size limit: {error}. Capture remains available; try a smaller edit."
                            );
                        }
                        Some(_) => {
                            self.correction_panel_status = format!(
                                "Edit was not committed because the project journal storage limit was reached: {error}"
                            );
                        }
                        None => {
                            self.canvas_status = format!("Edit was not committed: {error}");
                        }
                    }
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                }
                ProjectWriterAck::MetadataCommitted(_) => {}
                ProjectWriterAck::MetadataFailed {
                    error,
                    writer_poisoned,
                    storage_limit,
                } => {
                    if let Some(limit) =
                        storage_limit.filter(|limit| !writer_poisoned && limit.is_global_capacity())
                    {
                        self.enter_project_capacity_recovery(0, Vec::new(), limit);
                    } else if writer_poisoned {
                        self.mark_project_incomplete(format!(
                            "project metadata write failed: {error}"
                        ));
                    } else if storage_limit == Some(JournalStorageLimit::LineBytes) {
                        self.correction_panel_status = format!(
                            "Project metadata was not saved because one record exceeds the line-size limit: {error}. Pen capture remains available."
                        );
                    } else {
                        self.mark_project_incomplete(format!(
                            "project metadata write failed: {error}"
                        ));
                    }
                }
                ProjectWriterAck::ConvertSnapshot { batch_id, state } => {
                    let export_pending = self.pending_export.as_ref().is_some_and(|pending| {
                        pending.batch_id == batch_id && pending.result_receiver.is_none()
                    });
                    if export_pending {
                        self.start_export_worker(batch_id, Arc::from(state));
                    } else {
                        self.handle_convert_snapshot(batch_id, *state);
                    }
                }
                #[cfg(test)]
                ProjectWriterAck::SnapshotWritten(_)
                | ProjectWriterAck::CapacityFileHash(_)
                | ProjectWriterAck::CapacityJournalRead(_)
                | ProjectWriterAck::CapacitySnapshotRead(_) => {}
                ProjectWriterAck::RecognitionProjectionCommitted { batch_id, record } => {
                    let matches_pending = self.pending_convert.as_ref().is_some_and(|pending| {
                        matches!(
                            &pending.phase,
                            PendingConvertPhase::Persisting { batch_id: expected }
                                if *expected == batch_id
                        )
                    });
                    let is_current = matches_pending
                        && self.pending_convert.as_ref().is_some_and(|pending| {
                            pending.project_generation == self.project_generation
                        });
                    if matches_pending {
                        self.pending_convert = None;
                        if is_current {
                            if let JournalEvent::RecognitionProjection {
                                app_arrival_elapsed_ns,
                                projection,
                            } = record.event
                            {
                                let stored_projection = StoredRecognitionProjection {
                                    sequence: record.sequence,
                                    app_epoch_id: record.app_epoch_id,
                                    app_arrival_elapsed_ns,
                                    projection: *projection,
                                };
                                match CorrectionSession::from_durable_projection(stored_projection)
                                {
                                    Ok(session) => {
                                        self.correction_session = Some(session);
                                        self.cancel_stale_export();
                                        self.correction_panel_status =
                                            "New durable provider output opened; raw result is immutable.".to_owned();
                                    }
                                    Err(_) => {
                                        self.correction_panel_status =
                                            "Saved projection could not be opened for correction."
                                                .to_owned();
                                    }
                                }
                            }
                            self.canvas_status =
                                "Convert result was durably saved as a projection".to_owned();
                            self.request_redraw();
                        }
                    }
                }
                ProjectWriterAck::RecognitionProjectionFailed {
                    batch_id,
                    error,
                    writer_poisoned,
                    storage_limit,
                } => {
                    if let Some(limit) =
                        storage_limit.filter(|limit| !writer_poisoned && limit.is_global_capacity())
                    {
                        self.enter_project_capacity_recovery(0, Vec::new(), limit);
                    }
                    let matches_pending = self.pending_convert.as_ref().is_some_and(|pending| {
                        matches!(
                            &pending.phase,
                            PendingConvertPhase::Persisting { batch_id: expected }
                                if *expected == batch_id
                        )
                    });
                    let is_current = matches_pending
                        && self.pending_convert.as_ref().is_some_and(|pending| {
                            pending.project_generation == self.project_generation
                        });
                    if matches_pending {
                        self.pending_convert = None;
                        if writer_poisoned {
                            self.mark_project_incomplete(
                                "project journal synchronization failed while saving the Convert result".to_owned(),
                            );
                        } else if storage_limit == Some(JournalStorageLimit::LineBytes) {
                            self.correction_panel_status = format!(
                                "Convert result was not saved because one journal record exceeds the line-size limit: {error}. Pen capture remains available."
                            );
                        } else if storage_limit.is_some() {
                            self.correction_panel_status = format!(
                                "Convert result was not saved because the project journal storage limit was reached: {error}"
                            );
                        } else if is_current {
                            self.canvas_status =
                                "Convert result was rejected as stale or invalid; no projection was saved".to_owned();
                            self.request_redraw();
                        }
                    } else if writer_poisoned {
                        self.mark_project_incomplete(
                            "project journal synchronization failed while saving a Convert result"
                                .to_owned(),
                        );
                    }
                }
                ProjectWriterAck::RegionCorrectionCommitted { batch_id, record } => {
                    let matches_pending = self
                        .pending_correction
                        .as_ref()
                        .is_some_and(|pending| pending.batch_id == batch_id && pending.enqueued);
                    if matches_pending {
                        let mut saved_exactly = false;
                        let saved_correction = match record.event {
                            JournalEvent::RegionCorrection { correction, .. } => Some(*correction),
                            _ => None,
                        };
                        let exact = saved_correction.as_ref().is_some_and(|saved| {
                            self.pending_correction
                                .as_ref()
                                .is_some_and(|pending| *saved == *pending.correction)
                        });
                        if exact {
                            let acknowledged = saved_correction.as_ref().is_some_and(|saved| {
                                self.correction_session.as_mut().is_some_and(|session| {
                                    session.acknowledge_committed(saved).is_ok()
                                })
                            });
                            if acknowledged {
                                saved_exactly = true;
                                self.pending_correction = None;
                                self.correction_panel_status =
                                    "Correction durably saved for this projection.".to_owned();
                            } else {
                                self.mark_project_incomplete(
                                    "the saved correction did not match the frozen draft"
                                        .to_owned(),
                                );
                            }
                        } else {
                            self.pending_correction = None;
                            self.correction_panel_status =
                                "The saved correction did not match; the draft remains unsaved."
                                    .to_owned();
                        }
                        if self.close_state == CloseState::AwaitingCorrectionSave {
                            if self.close_after_correction_ack && saved_exactly {
                                self.begin_confirmed_shutdown();
                            } else {
                                self.close_state = CloseState::Open;
                                self.close_after_correction_ack = false;
                                self.correction_panel_status = if saved_exactly {
                                    "Correction saved. Close again to shut down the project."
                                        .to_owned()
                                } else {
                                    "Correction was not saved; the project remains open for recovery."
                                        .to_owned()
                                };
                            }
                        }
                        self.request_redraw();
                    }
                }
                ProjectWriterAck::RegionCorrectionFailed {
                    batch_id,
                    error,
                    writer_poisoned,
                    storage_limit,
                } => {
                    if let Some(limit) =
                        storage_limit.filter(|limit| !writer_poisoned && limit.is_global_capacity())
                    {
                        self.enter_project_capacity_recovery(0, Vec::new(), limit);
                    }
                    let matches_pending = self
                        .pending_correction
                        .as_ref()
                        .is_some_and(|pending| pending.batch_id == batch_id);
                    if matches_pending {
                        self.pending_correction = None;
                    }
                    if writer_poisoned {
                        self.mark_project_incomplete(
                            "project journal synchronization failed while saving a correction"
                                .to_owned(),
                        );
                    } else if matches_pending {
                        self.correction_panel_status = match storage_limit {
                            Some(JournalStorageLimit::LineBytes) => format!(
                                "Correction was not saved because one journal record exceeds the line-size limit: {error}. The draft remains unsaved; copy it or make a smaller correction. Pen capture remains available."
                            ),
                            Some(limit) => format!(
                                "Correction was not saved because the project journal {limit:?} limit was reached ({error}). The draft remains unsaved; copy it or start a new project before retrying."
                            ),
                            None => {
                                "Correction was stale or invalid; the draft is retained and can be copied or edited.".to_owned()
                            }
                        };
                    }
                    if self.close_state == CloseState::AwaitingCorrectionSave {
                        self.close_state = CloseState::Open;
                        self.close_after_correction_ack = false;
                    }
                    self.request_redraw();
                }
                ProjectWriterAck::Finished(result) => {
                    if self.close_state == CloseState::FinishingProject {
                        self.project_finish_result = Some(result);
                    } else if let Err(error) = result {
                        self.startup_error = Some(format!("project finalization failed: {error}"));
                    }
                }
            }
        }
    }

    fn handle_convert_snapshot(&mut self, batch_id: u64, state: JournalReplayState) {
        let Some(mut pending) = self.pending_convert.take() else {
            return;
        };
        let phase = std::mem::replace(&mut pending.phase, PendingConvertPhase::Transitioning);
        match phase {
            PendingConvertPhase::SnapshotForPreparation {
                batch_id: expected_batch,
            } if expected_batch == batch_id => {
                if !self.convert_context_is_current(&pending) {
                    self.canvas_status =
                        "Convert canceled because the selected view changed before snapshot"
                            .to_owned();
                    self.request_redraw();
                    return;
                }
                if state.journal_id != self.project_journal_id {
                    self.canvas_status =
                        "Convert snapshot belongs to a different project".to_owned();
                    self.request_redraw();
                    return;
                }
                let Some(provider) = self.local_convert_provider.clone() else {
                    self.canvas_status =
                        "Convert unavailable: no explicit local provider configuration is loaded"
                            .to_owned();
                    self.request_redraw();
                    return;
                };
                let request_id =
                    format!("convert-{}-{}", self.active_session_id, pending.generation);
                match ConvertPreparationTask::start(
                    state,
                    pending.selected_strokes_in_ui_order.clone(),
                    request_id,
                    pending.line_id.clone(),
                    provider,
                ) {
                    Ok(task) => {
                        pending.phase = PendingConvertPhase::Preparing {
                            task: Box::new(task),
                            revalidate: None,
                        };
                        self.pending_convert = Some(pending);
                        self.canvas_status =
                            "Convert is preparing a bounded canonical request".to_owned();
                    }
                    Err(_) => {
                        self.canvas_status =
                            "Convert could not start its bounded preparation worker".to_owned();
                    }
                }
                self.request_redraw();
            }
            PendingConvertPhase::SnapshotForValidation {
                batch_id: expected_batch,
                execution,
            } if expected_batch == batch_id => {
                if !self.convert_context_is_current(&pending) {
                    self.canvas_status =
                        "Convert result was discarded because its selected view changed".to_owned();
                    self.request_redraw();
                    return;
                }
                if state.journal_id != self.project_journal_id {
                    self.canvas_status = "Convert result belongs to a different project".to_owned();
                    self.request_redraw();
                    return;
                }
                let (Some(request), Some(provider)) = (
                    pending.request.as_ref(),
                    self.local_convert_provider.clone(),
                ) else {
                    self.canvas_status =
                        "Convert lost its explicit provider or frozen request".to_owned();
                    self.request_redraw();
                    return;
                };
                match ConvertPreparationTask::start(
                    state,
                    pending.selected_strokes_in_ui_order.clone(),
                    request.request_id.clone(),
                    pending.line_id.clone(),
                    provider,
                ) {
                    Ok(task) => {
                        pending.phase = PendingConvertPhase::Preparing {
                            task: Box::new(task),
                            revalidate: Some(execution),
                        };
                        self.pending_convert = Some(pending);
                        self.canvas_status =
                            "Convert is recomputing the current input identity before saving"
                                .to_owned();
                    }
                    Err(_) => {
                        self.canvas_status =
                            "Convert could not start its bounded revalidation worker".to_owned();
                    }
                }
                self.request_redraw();
            }
            other => {
                pending.phase = other;
                self.pending_convert = Some(pending);
            }
        }
    }

    fn poll_convert(&mut self) {
        if self.pending_convert.as_ref().is_some_and(|pending| {
            !matches!(&pending.phase, PendingConvertPhase::Persisting { .. })
                && !self.convert_context_is_current(pending)
        }) {
            self.cancel_convert(
                "Convert canceled because the project or selected view changed".to_owned(),
            );
            if self.pending_convert.is_none() {
                return;
            }
        }

        if self.retry_pending_convert_writer_command() {
            return;
        }

        let preparation_result =
            self.pending_convert
                .as_mut()
                .and_then(|pending| match &mut pending.phase {
                    PendingConvertPhase::Preparing { task, .. } => task.try_receive(),
                    _ => None,
                });
        if let Some(result) = preparation_result {
            self.handle_prepared_conversion(result);
        }

        let provider_poll =
            if self.pending_convert.as_ref().is_some_and(|pending| {
                matches!(&pending.phase, PendingConvertPhase::ProviderRunning)
            }) || (self.close_state != CloseState::Open
                && self.pending_convert.is_none()
                && self.provider_worker.is_some())
            {
                self.provider_worker
                    .as_ref()
                    .map(ProviderWorkerHandle::try_receive)
            } else {
                None
            };
        if let Some(provider_poll) = provider_poll {
            if self.pending_convert.is_some() {
                self.handle_provider_poll(provider_poll);
            } else if !matches!(provider_poll, ProviderWorkerPoll::Pending) {
                self.provider_worker = None;
            }
        }
    }

    fn retry_pending_convert_writer_command(&mut self) -> bool {
        let Some(mut pending) = self.pending_convert.take() else {
            return false;
        };
        let phase = std::mem::replace(&mut pending.phase, PendingConvertPhase::Transitioning);
        match phase {
            PendingConvertPhase::QueueSnapshotForPreparation { batch_id } => {
                if pending.cancelled || !self.convert_context_is_current(&pending) {
                    self.canvas_status =
                        "Convert intent was discarded because its selected view changed".to_owned();
                    self.request_redraw();
                    return true;
                }
                let result = self
                    .project_writer
                    .as_mut()
                    .map(|writer| writer.try_snapshot_for_convert(batch_id));
                match result {
                    Some(Ok(())) => {
                        pending.phase = PendingConvertPhase::SnapshotForPreparation { batch_id };
                        self.canvas_status =
                            "Convert snapshot queued after earlier accepted writes".to_owned();
                    }
                    Some(Err(
                        ProjectQueueError::QueueFull | ProjectQueueError::Backpressure { .. },
                    )) => {
                        pending.phase =
                            PendingConvertPhase::QueueSnapshotForPreparation { batch_id };
                        self.canvas_status =
                            "Convert intent retained; waiting for project writer capacity"
                                .to_owned();
                    }
                    Some(Err(
                        ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. },
                    ))
                    | None => {
                        self.canvas_status =
                            "Convert intent was not submitted because the project writer stopped"
                                .to_owned();
                        self.request_redraw();
                        return true;
                    }
                }
                self.pending_convert = Some(pending);
                self.request_redraw();
                true
            }
            PendingConvertPhase::QueueSnapshotForValidation {
                batch_id,
                execution,
            } => {
                if pending.cancelled || !self.convert_context_is_current(&pending) {
                    self.canvas_status =
                        "Convert result was discarded because its selected view changed".to_owned();
                    self.request_redraw();
                    return true;
                }
                let result = self
                    .project_writer
                    .as_mut()
                    .map(|writer| writer.try_snapshot_for_convert(batch_id));
                match result {
                    Some(Ok(())) => {
                        pending.phase = PendingConvertPhase::SnapshotForValidation {
                            batch_id,
                            execution,
                        };
                        self.canvas_status =
                            "Convert is revalidating its result against the latest durable view"
                                .to_owned();
                    }
                    Some(Err(
                        ProjectQueueError::QueueFull | ProjectQueueError::Backpressure { .. },
                    )) => {
                        pending.phase = PendingConvertPhase::QueueSnapshotForValidation {
                            batch_id,
                            execution,
                        };
                        self.canvas_status =
                            "Convert is waiting for project writer capacity before revalidation"
                                .to_owned();
                    }
                    Some(Err(
                        ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. },
                    ))
                    | None => {
                        self.canvas_status =
                            "Convert result was discarded: project writer stopped".to_owned();
                        self.request_redraw();
                        return true;
                    }
                }
                self.pending_convert = Some(pending);
                self.request_redraw();
                true
            }
            PendingConvertPhase::QueueProjectionCommit {
                batch_id,
                app_arrival_elapsed_ns,
                projection,
            } => {
                if pending.cancelled || !self.convert_context_is_current(&pending) {
                    self.canvas_status =
                        "Convert result was discarded because its selected view changed".to_owned();
                    self.request_redraw();
                    return true;
                }
                let result = self.project_writer.as_mut().map(|writer| {
                    writer.try_append_recognition_projection(
                        batch_id,
                        *projection,
                        app_arrival_elapsed_ns,
                    )
                });
                match result {
                    Some(Ok(())) => {
                        pending.phase = PendingConvertPhase::Persisting { batch_id };
                        self.canvas_status =
                            "Convert projection queued for atomic journal validation and save"
                                .to_owned();
                    }
                    Some(Err(ProjectionQueueError::QueueFull(projection))) => {
                        pending.phase = PendingConvertPhase::QueueProjectionCommit {
                            batch_id,
                            app_arrival_elapsed_ns,
                            projection,
                        };
                        self.canvas_status =
                            "Convert is waiting for project writer capacity before saving"
                                .to_owned();
                    }
                    Some(Err(ProjectionQueueError::WorkerStopped)) | None => {
                        self.canvas_status =
                            "Convert result was not saved: project writer stopped".to_owned();
                        self.request_redraw();
                        return true;
                    }
                }
                self.pending_convert = Some(pending);
                self.request_redraw();
                true
            }
            other => {
                pending.phase = other;
                self.pending_convert = Some(pending);
                false
            }
        }
    }

    fn handle_prepared_conversion(
        &mut self,
        result: Result<PreparedConversionV1, ConvertPreparationError>,
    ) {
        let Some(mut pending) = self.pending_convert.take() else {
            return;
        };
        let phase = std::mem::replace(&mut pending.phase, PendingConvertPhase::Transitioning);
        let revalidate = match phase {
            PendingConvertPhase::Preparing { revalidate, .. } => revalidate,
            other => {
                pending.phase = other;
                self.pending_convert = Some(pending);
                return;
            }
        };
        if pending.cancelled {
            self.request_redraw();
            return;
        }
        if !self.convert_context_is_current(&pending) {
            return;
        }
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                self.canvas_status = convert_preparation_message(error).to_owned();
                self.request_redraw();
                return;
            }
        };
        if let Some(execution) = revalidate {
            self.finish_convert_revalidation(pending, prepared, *execution);
            return;
        }

        let Some(provider) = self.local_convert_provider.as_ref() else {
            self.canvas_status =
                "Convert unavailable: explicit provider configuration is no longer available"
                    .to_owned();
            self.request_redraw();
            return;
        };
        let worker = match provider.start_worker() {
            Ok(worker) => worker,
            Err(_) => {
                self.canvas_status = "Convert provider worker could not be started".to_owned();
                self.request_redraw();
                return;
            }
        };
        match worker.try_submit(prepared.request.clone()) {
            Ok(()) => {
                pending.request = Some(prepared.request);
                pending.ink_binding = Some(prepared.ink_binding);
                pending.generated_raster = prepared.generated_raster;
                pending.phase = PendingConvertPhase::ProviderRunning;
                self.provider_worker = Some(worker);
                self.pending_convert = Some(pending);
                self.canvas_status =
                    "Convert is waiting for the explicit local provider".to_owned();
            }
            Err(ProviderSubmitError::Backpressure(_)) => {
                self.canvas_status =
                    "Convert provider is busy; no fallback was attempted".to_owned();
            }
            Err(ProviderSubmitError::Stopped(_)) => {
                self.canvas_status =
                    "Convert provider stopped before accepting the request".to_owned();
            }
            Err(ProviderSubmitError::Invalid(_)) => {
                self.canvas_status = "Convert request was rejected by M4 validation".to_owned();
            }
        }
        self.request_redraw();
    }

    fn finish_convert_revalidation(
        &mut self,
        mut pending: PendingConvert,
        prepared: PreparedConversionV1,
        execution: ProviderExecution,
    ) {
        if !self.convert_context_is_current(&pending) {
            self.canvas_status = "Convert result was discarded because its view changed".to_owned();
            self.request_redraw();
            return;
        }
        let (Some(request), Some(binding)) = (pending.request.as_ref(), pending.ink_binding.take())
        else {
            self.canvas_status = "Convert result lost its frozen source binding".to_owned();
            self.request_redraw();
            return;
        };
        if prepared.request.input_view_id != request.input_view_id
            || prepared.request.region_id != request.region_id
            || prepared.request.line_id != request.line_id
            || prepared.request.requested_input_modalities != request.requested_input_modalities
            || prepared.request.provider_configuration != request.provider_configuration
            || prepared.request.provider_configuration_fingerprint
                != request.provider_configuration_fingerprint
            || prepared.ink_binding.ink_binding_sha256 != binding.ink_binding_sha256
            || prepared.ink_binding.selected_strokes != binding.selected_strokes
            || prepared.ink_binding.source_sample_sequences != binding.source_sample_sequences
            || prepared.ink_binding.stroke_views != binding.stroke_views
            || !same_generated_raster_output(
                pending.generated_raster.as_ref(),
                prepared.generated_raster.as_ref(),
            )
        {
            self.canvas_status =
                "Convert result is stale: current selected ink/view differs from its request"
                    .to_owned();
            self.request_redraw();
            return;
        }
        if validate_result_for_current_view(
            request,
            &execution.result,
            &prepared.request.source_revision,
            &prepared.request.input_view_id,
        )
        .is_err()
        {
            self.canvas_status =
                "Convert result is stale or does not match its exact M4 request".to_owned();
            self.request_redraw();
            return;
        }
        let projection = match projection_from_execution(
            request,
            binding,
            pending.generated_raster.take(),
            &execution,
        ) {
            Ok(projection) => projection,
            Err(_) => {
                self.canvas_status =
                    "Convert result exceeded the bounded projection format".to_owned();
                self.request_redraw();
                return;
            }
        };
        let Some(batch_id) = self.allocate_project_batch_id() else {
            self.canvas_status = "Convert save identifier exhausted".to_owned();
            self.request_redraw();
            return;
        };
        let Some(writer) = self.project_writer.as_mut() else {
            self.canvas_status = "Convert could not save: project writer is unavailable".to_owned();
            self.request_redraw();
            return;
        };
        let app_arrival_elapsed_ns = self.app_clock_origin.elapsed().as_nanos();
        match writer.try_append_recognition_projection(batch_id, projection, app_arrival_elapsed_ns)
        {
            Ok(()) => {
                pending.phase = PendingConvertPhase::Persisting { batch_id };
                self.pending_convert = Some(pending);
                self.canvas_status =
                    "Convert projection queued for atomic journal validation and save".to_owned();
            }
            Err(ProjectionQueueError::QueueFull(projection)) => {
                pending.phase = PendingConvertPhase::QueueProjectionCommit {
                    batch_id,
                    app_arrival_elapsed_ns,
                    projection,
                };
                self.pending_convert = Some(pending);
                self.canvas_status =
                    "Convert is waiting for project writer capacity before saving".to_owned();
            }
            Err(ProjectionQueueError::WorkerStopped) => {
                self.canvas_status =
                    "Convert result was not saved: project writer stopped".to_owned();
            }
        }
        self.request_redraw();
    }

    fn handle_provider_poll(&mut self, poll: ProviderWorkerPoll) {
        match poll {
            ProviderWorkerPoll::Pending => {}
            ProviderWorkerPoll::Stopped => {
                self.provider_worker = None;
                self.pending_convert = None;
                self.canvas_status = "Convert provider worker stopped".to_owned();
                self.request_redraw();
            }
            ProviderWorkerPoll::Outcome(outcome) => {
                let Some(mut pending) = self.pending_convert.take() else {
                    self.provider_worker = None;
                    return;
                };
                let Some(request) = pending.request.as_ref() else {
                    self.provider_worker = None;
                    self.canvas_status = "Convert result had no matching frozen request".to_owned();
                    self.request_redraw();
                    return;
                };
                if !matches!(&pending.phase, PendingConvertPhase::ProviderRunning)
                    || outcome.request_id != request.request_id
                    || !self.convert_context_is_current(&pending)
                {
                    self.provider_worker = None;
                    self.canvas_status = "Convert result was discarded as stale".to_owned();
                    self.request_redraw();
                    return;
                }
                let execution = match outcome.outcome {
                    Ok(execution) => execution,
                    Err(error) => {
                        #[cfg(test)]
                        {
                            self.last_provider_error_code =
                                Some(safe_provider_error_code_for_test(&error.kind));
                        }
                        self.provider_worker = None;
                        self.canvas_status =
                            convert_provider_failure_message(&error.kind).to_owned();
                        self.request_redraw();
                        return;
                    }
                };
                if self
                    .local_convert_provider
                    .as_ref()
                    .is_none_or(|provider| execution.provider.provider_id != provider.provider_id)
                {
                    self.provider_worker = None;
                    self.canvas_status =
                        "Convert provider identity differs from the explicit local selection"
                            .to_owned();
                    self.request_redraw();
                    return;
                }
                if validate_result_for_current_view(
                    request,
                    &execution.result,
                    &request.source_revision,
                    &request.input_view_id,
                )
                .is_err()
                {
                    self.provider_worker = None;
                    self.canvas_status =
                        "Convert result did not match its exact frozen M4 request".to_owned();
                    self.request_redraw();
                    return;
                }
                self.provider_worker = None;
                let Some(batch_id) = self.allocate_project_batch_id() else {
                    self.canvas_status = "Convert validation identifier exhausted".to_owned();
                    self.request_redraw();
                    return;
                };
                let Some(writer) = self.project_writer.as_mut() else {
                    self.canvas_status =
                        "Convert could not revalidate: project writer is unavailable".to_owned();
                    self.request_redraw();
                    return;
                };
                let execution = Box::new(execution);
                match writer.try_snapshot_for_convert(batch_id) {
                    Ok(()) => {
                        pending.phase = PendingConvertPhase::SnapshotForValidation {
                            batch_id,
                            execution,
                        };
                        self.pending_convert = Some(pending);
                        self.canvas_status =
                            "Convert is revalidating its result against the latest durable view"
                                .to_owned();
                    }
                    Err(ProjectQueueError::QueueFull | ProjectQueueError::Backpressure { .. }) => {
                        pending.phase = PendingConvertPhase::QueueSnapshotForValidation {
                            batch_id,
                            execution,
                        };
                        self.pending_convert = Some(pending);
                        self.canvas_status =
                            "Convert is waiting for project writer capacity before revalidation"
                                .to_owned();
                    }
                    Err(ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. }) => {
                        self.canvas_status =
                            "Convert result was discarded: project writer stopped".to_owned();
                    }
                }
                self.request_redraw();
            }
        }
    }

    fn mark_project_incomplete(&mut self, reason: String) {
        self.project_generation = self.project_generation.saturating_add(1);
        self.cancel_stale_export();
        if self.pending_convert.as_ref().is_some_and(|pending| {
            !matches!(&pending.phase, PendingConvertPhase::Persisting { .. })
        }) {
            self.cancel_convert(
                "Convert canceled because the project stopped accepting writes".to_owned(),
            );
        }
        self.project_incomplete_reason
            .get_or_insert_with(|| reason.clone());
        self.canvas_status = format!("CAPTURE INCOMPLETE: {reason}");
        self.canvas_scene.discard_all_preview_strokes();
        self.canvas_tool_gesture_tracker.cancel_all();
        self.deferred_canvas_intents.clear();
        self.probe_state.borrow_mut().mark_project_incomplete();
        if self.capture_mode == CaptureMode::Wintab {
            let mut state = self.probe_state.borrow_mut();
            self.wintab
                .borrow_mut()
                .request_close_after_storage_limit(&mut state);
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn retain_unwritten_capture_batch(&mut self, batch_id: u64, events: Vec<DirectCaptureEvent>) {
        if events.is_empty() {
            return;
        }
        self.unwritten_capture_batches
            .push(UnwrittenCaptureBatch { batch_id, events });
        self.unwritten_capture_batches
            .sort_by_key(|batch| batch.batch_id);
    }

    fn unwritten_capture_recovery_counts(&self) -> (usize, usize) {
        self.unwritten_capture_batches.iter().fold(
            (0usize, 0usize),
            |(event_count, sample_count), batch| {
                (
                    event_count.saturating_add(batch.events.len()),
                    sample_count.saturating_add(direct_capture_sample_count(&batch.events)),
                )
            },
        )
    }

    fn enter_project_capacity_recovery(
        &mut self,
        batch_id: u64,
        events: Vec<DirectCaptureEvent>,
        limit: JournalStorageLimit,
    ) {
        self.enter_project_capture_recovery(batch_id, events, limit, true);
    }

    fn enter_project_line_capture_recovery(
        &mut self,
        batch_id: u64,
        events: Vec<DirectCaptureEvent>,
    ) {
        self.enter_project_capture_recovery(
            batch_id,
            events,
            JournalStorageLimit::LineBytes,
            false,
        );
    }

    fn enter_project_capture_recovery(
        &mut self,
        batch_id: u64,
        events: Vec<DirectCaptureEvent>,
        limit: JournalStorageLimit,
        global_capacity_stop: bool,
    ) {
        let first_failure = self.project_capacity_recovery.is_none();
        self.retain_unwritten_capture_batch(batch_id, events);
        if let Some((deferred_batch_id, _, deferred_events)) = self.deferred_capture_batch.take() {
            self.retain_unwritten_capture_batch(deferred_batch_id, deferred_events);
        }
        self.deferred_canvas_intents.clear();
        self.deferred_pane_actions.clear();
        if let Some(recovery) = self.project_capacity_recovery.as_mut() {
            if global_capacity_stop {
                recovery.limit = limit;
                recovery.global_capacity_stop = true;
            }
        } else {
            self.project_capacity_recovery = Some(ProjectCapacityRecovery {
                limit,
                global_capacity_stop,
            });
        }
        if first_failure {
            let recovery = self
                .project_capacity_recovery
                .as_ref()
                .expect("capacity recovery state was created");
            let incomplete_reason = if recovery.global_capacity_stop {
                format!("project journal {} limit reached", recovery.limit_label())
            } else {
                "a required capture record exceeded the journal line-size limit".to_owned()
            };
            self.mark_project_incomplete(incomplete_reason);
        }
        let label = self
            .project_capacity_recovery
            .as_ref()
            .expect("capacity recovery state was created")
            .limit_label();
        let (retained_events, retained_samples) = self.unwritten_capture_recovery_counts();
        let message = if self
            .project_capacity_recovery
            .as_ref()
            .is_some_and(|recovery| recovery.global_capacity_stop)
        {
            format!(
                "Project {label} limit reached. Earlier saved input remains; some recent pen input may not have been saved. {retained_samples} input {} across {retained_events} {} remain held in memory. Stay open to retain available recovery data, or explicitly confirm closing the incomplete project.",
                if retained_samples == 1 {
                    "sample"
                } else {
                    "samples"
                },
                if retained_events == 1 {
                    "event"
                } else {
                    "events"
                }
            )
        } else {
            format!(
                "A required raw capture record exceeded the journal line-size limit. Earlier saved input remains; some recent pen input may not have been saved. {retained_samples} input {} across {retained_events} {} remain held in memory. Capture stopped to preserve order. Stay open or explicitly confirm closing the incomplete project.",
                if retained_samples == 1 {
                    "sample"
                } else {
                    "samples"
                },
                if retained_events == 1 {
                    "event"
                } else {
                    "events"
                }
            )
        };
        self.correction_panel_status = message;
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn apply_capture_preview_events(
        &mut self,
        events: &[DirectCaptureEvent],
    ) -> Result<(), canvas::CanvasError> {
        for event in events {
            match event {
                DirectCaptureEvent::StrokeStarted {
                    target, view_frame, ..
                } => self
                    .canvas_scene
                    .begin_preview_stroke(target.clone(), *view_frame)?,
                DirectCaptureEvent::PhysicalSample(sample) => {
                    self.canvas_scene.append_preview_sample(
                        sample,
                        &self.project_journal_id,
                        true,
                    )?;
                }
                DirectCaptureEvent::StrokeCommitRequested { .. } => {}
                DirectCaptureEvent::UnmatchedNativeUp { .. } => {}
                DirectCaptureEvent::StrokeInterrupted { target, reason, .. } => {
                    self.canvas_scene.discard_preview_stroke(target);
                    self.canvas_status =
                        format!("Stroke interrupted: {reason:?}; raw samples retained");
                }
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
        Ok(())
    }

    fn discard_preview_capture_events(&mut self, events: &[DirectCaptureEvent]) {
        for event in events {
            match event {
                DirectCaptureEvent::StrokeStarted { target, .. }
                | DirectCaptureEvent::StrokeInterrupted { target, .. }
                | DirectCaptureEvent::StrokeCommitRequested { target, .. } => {
                    self.canvas_scene.discard_preview_stroke(target);
                }
                DirectCaptureEvent::UnmatchedNativeUp { .. } => {}
                DirectCaptureEvent::PhysicalSample(sample) => {
                    if let Some(stroke_id) = sample.stroke_id.as_deref() {
                        let target = journal::StrokeRef {
                            journal_id: self.project_journal_id.clone(),
                            session_id: sample.session_id.clone(),
                            source_api: sample.source_api.clone(),
                            device_id: sample.source_device_id.clone(),
                            pointer_id: sample.pointer_id,
                            stroke_id: stroke_id.to_owned(),
                        };
                        self.canvas_scene.discard_preview_stroke(&target);
                    }
                }
            }
        }
    }

    fn enqueue_control_capture_events(
        &mut self,
        events: Vec<DirectCaptureEvent>,
    ) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        self.apply_capture_preview_events(&events)
            .map_err(|error| format!("could not update interruption preview: {error:?}"))?;
        if let Some((_, _, pending_events)) = self.deferred_capture_batch.as_mut() {
            pending_events
                .try_reserve(events.len())
                .map_err(|_| "could not retain a bounded pending interruption".to_owned())?;
            pending_events.extend(events);
            return Ok(());
        }
        if self.project_incomplete_reason.is_some() {
            return Err("project already stopped accepting capture".to_owned());
        }
        let batch_id = self
            .allocate_project_batch_id()
            .ok_or_else(|| "project command identifier exhausted".to_owned())?;
        let last_message_sequence = self.last_project_message_sequence;
        let result = self
            .project_writer
            .as_mut()
            .ok_or_else(|| "project writer is unavailable".to_owned())?
            .try_capture_batch(batch_id, events);
        match result {
            Ok(()) => Ok(()),
            Err(ProjectQueueError::Backpressure {
                batch_id,
                events,
                queued_samples,
            }) => {
                self.deferred_capture_batch = Some((batch_id, last_message_sequence, events));
                self.probe_state
                    .borrow_mut()
                    .mark_project_writer_backpressure(queued_samples, 8);
                self.project_incomplete_reason = Some(
                    "project writer backpressure: a view-change interruption is retained pending queue space"
                        .to_owned(),
                );
                self.canvas_status = self.project_incomplete_reason.clone().unwrap_or_default();
                Ok(())
            }
            Err(ProjectQueueError::Stopped { batch_id, events }) => {
                let omitted_samples = direct_capture_sample_count(&events);
                self.discard_preview_capture_events(&events);
                Err(format!(
                    "project writer stopped before interruption batch {batch_id} was accepted ({} events, {omitted_samples} samples)",
                    events.len()
                ))
            }
            Err(ProjectQueueError::QueueFull | ProjectQueueError::WorkerStopped) => {
                Err("project writer command queue is unavailable".to_owned())
            }
        }
    }

    fn interrupt_active_canvas_strokes(&mut self, reason: StrokeInterruptionReason) {
        let events = match self
            .direct_input_tracker
            .interrupt_active_strokes(reason, self.app_clock_origin.elapsed().as_nanos())
        {
            Ok(events) => events,
            Err(error) => {
                self.mark_project_incomplete(format!(
                    "could not represent view-change interruption: {error:?}"
                ));
                return;
            }
        };
        self.canvas_tool_gesture_tracker.cancel_all();
        if let Err(error) = self.enqueue_control_capture_events(events) {
            self.mark_project_incomplete(error);
        }
    }

    fn observe_canvas_window_frame(&mut self, scale_override: Option<f64>) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let Some(origin) = raw_client_screen_origin(window) else {
            self.mark_project_incomplete(
                "could not map the live client origin to screen pixels".to_owned(),
            );
            return;
        };
        let scale = scale_override.unwrap_or_else(|| window.scale_factor());
        if !scale.is_finite() || scale <= 0.0 {
            self.mark_project_incomplete("window reported an invalid DPI scale factor".to_owned());
            return;
        }
        let changed = self
            .canvas_origin
            .is_some_and(|previous| previous != origin)
            || self.canvas_dpi_scale_factor.to_bits() != scale.to_bits();
        if changed {
            self.interrupt_active_canvas_strokes(
                StrokeInterruptionReason::CanvasViewTransformChanged,
            );
        }
        self.canvas_origin = Some(origin);
        self.canvas_dpi_scale_factor = scale;
    }

    fn try_send_deferred_capture_batch(&mut self) {
        if self.project_writer_stopped_with_deferred_batch {
            return;
        }
        if !modal_canonical_capture_permitted(self.owned_dialog_open) {
            return;
        }
        let Some((batch_id, last_message_sequence, events)) = self.deferred_capture_batch.take()
        else {
            return;
        };
        let Some(project_writer) = self.project_writer.as_mut() else {
            let omitted_samples = direct_capture_sample_count(&events);
            self.deferred_pane_actions.clear();
            self.mark_project_incomplete(format!(
                "project writer unavailable; deferred batch {batch_id} had {} events and {omitted_samples} samples not accepted",
                events.len()
            ));
            return;
        };
        let result = project_writer.try_capture_batch(batch_id, events);
        match result {
            Ok(()) => {
                self.last_project_message_sequence = last_message_sequence;
                let intents = std::mem::take(&mut self.deferred_canvas_intents);
                self.apply_canvas_tool_intents(intents);
                let pane_actions = std::mem::take(&mut self.deferred_pane_actions);
                for action in pane_actions {
                    self.dispatch_pane_action(action);
                }
            }
            Err(ProjectQueueError::Backpressure {
                batch_id,
                events,
                queued_samples,
            }) => {
                self.deferred_capture_batch = Some((batch_id, last_message_sequence, events));
                self.probe_state
                    .borrow_mut()
                    .mark_project_writer_backpressure(queued_samples, 8);
                self.project_incomplete_reason.get_or_insert_with(|| {
                    "project writer queue saturated; capture stopped with a bounded pending batch"
                        .to_owned()
                });
                self.canvas_status = self.project_incomplete_reason.clone().unwrap_or_default();
            }
            Err(ProjectQueueError::Stopped {
                batch_id: stopped_batch_id,
                events,
            }) => {
                self.deferred_pane_actions.clear();
                let omitted_samples = direct_capture_sample_count(&events);
                if self.poisoned_close_prompt_pending || self.poisoned_close_recovery_active {
                    let retained_events = events.len();
                    self.deferred_capture_batch =
                        Some((stopped_batch_id, last_message_sequence, events));
                    self.project_writer_stopped_with_deferred_batch = true;
                    self.mark_project_incomplete(format!(
                        "project writer stopped before queued batch {stopped_batch_id} committed; {retained_events} events and {omitted_samples} samples remain held in memory"
                    ));
                } else {
                    self.mark_project_incomplete(format!(
                        "project writer stopped before queued batch {stopped_batch_id} committed; {} events and {omitted_samples} samples remain unwritten",
                        events.len()
                    ));
                }
            }
            Err(ProjectQueueError::QueueFull | ProjectQueueError::WorkerStopped) => {
                self.deferred_pane_actions.clear();
                self.mark_project_incomplete(
                    "project writer command queue is unavailable".to_owned(),
                );
            }
        }
    }

    fn process_pending_project_capture(&mut self) {
        if self.close_state != CloseState::Open
            || !modal_canonical_capture_permitted(self.owned_dialog_open)
        {
            return;
        }
        if !self.sync_modal_pointer_ownership() {
            return;
        }
        if self.read_only_project.is_some() {
            self.process_read_only_project_pointer_input();
            return;
        }
        self.drain_project_writer_acks();
        self.retry_pending_correction();
        if self.deferred_capture_batch.is_some() {
            self.try_send_deferred_capture_batch();
            return;
        }
        if self.project_incomplete_reason.is_some() {
            return;
        }

        if self.project_writer.is_none() {
            self.mark_project_incomplete("project writer is unavailable for capture".to_owned());
            return;
        }

        let pending_len = self.probe_state.borrow().pending_records().len();
        let new_range = self.pending_record_cursor.take_new_range(pending_len);
        if new_range.is_empty() {
            return;
        }

        let capture_mode = self.capture_mode;
        let prior_message_sequence = self.last_project_message_sequence;
        let client_origin = self.canvas_origin;
        let client_size = self.client_size;
        let direct_pane_layout = if capture_mode == CaptureMode::DirectWmPointer {
            match self.correction_pane_layout() {
                Ok(layout) => Some(layout),
                Err(_) => {
                    self.correction_panel_status =
                        "Pane measurement is unavailable; Direct pane actions are paused."
                            .to_owned();
                    self.request_redraw();
                    None
                }
            }
        } else {
            None
        };
        let current_stroke_view_frame = (capture_mode == CaptureMode::DirectWmPointer)
            .then(|| self.current_stroke_view_frame());

        let mut events = Vec::new();
        let mut tool_intents = Vec::new();
        let mut pane_actions = Vec::new();
        let mut last_message_sequence = self.last_project_message_sequence;
        let mut conversion_error = None;
        {
            let state = self.probe_state.borrow();
            for index in new_range {
                if state.pending_record_is_modal_owned(index) {
                    continue;
                }
                let record = &state.pending_records()[index];
                if let ProbeRecord::Lifecycle(lifecycle) = record
                    && lifecycle.kind != LifecycleEventKind::DirectPointerCaptureChanged
                    && lifecycle.pointer_id_raw.is_some_and(|pointer_id| {
                        self.direct_ui_pointer_owners
                            .has_modal_pointer_id(pointer_id)
                    })
                {
                    continue;
                }
                match record {
                    ProbeRecord::DirectPenHistory(batch)
                        if capture_mode == CaptureMode::DirectWmPointer
                            && batch.message_sequence > prior_message_sequence =>
                    {
                        let (ui_route, completed_action) = route_direct_batch_to_correction_ui(
                            &mut self.direct_ui_pointer_owners,
                            batch,
                            client_origin,
                            client_size,
                            direct_pane_layout.as_ref(),
                        );
                        if ui_route == DirectUiPointerRoute::CapacityExceeded {
                            conversion_error = Some(
                                "Direct pointer ownership capacity reached; capture stopped rather than reassigning a live gesture"
                                    .to_owned(),
                            );
                            break;
                        }
                        if ui_route == DirectUiPointerRoute::ModalOwned {
                            last_message_sequence = batch.message_sequence;
                            continue;
                        }
                        if let Some(action) = completed_action {
                            if pane_actions.len() >= MAX_DEFERRED_PANE_ACTIONS
                                || pane_actions.try_reserve(1).is_err()
                            {
                                conversion_error = Some(
                                    "correction-pane action batch exceeded its fixed capacity"
                                        .to_owned(),
                                );
                                break;
                            }
                            pane_actions.push(action);
                        }
                        let converted = if ui_route == DirectUiPointerRoute::Unowned {
                            (|| {
                                let mut raw_events =
                                    if batch.message_kind == PointerMessageKind::Down {
                                        self.canvas_tool_gesture_tracker
                                            .cancel_pointer_id(Some(batch.pointer_id_requested));
                                        self.direct_input_tracker.interrupt_pointer_id(
                                            batch.pointer_id_requested,
                                            StrokeInterruptionReason::PointerDownBeforePenUp,
                                            batch.hook_observed_elapsed_ns,
                                        )?
                                    } else {
                                        Vec::new()
                                    };
                                let mut unowned =
                                    canvas::CanvasInputTracker::direct_batch_to_unowned_events(
                                        batch,
                                        &self.active_session_id,
                                        Some(&self.active_config_id),
                                    )?;
                                raw_events
                                    .try_reserve(unowned.len())
                                    .map_err(|_| canvas::CanvasError::PointCapacityReached)?;
                                raw_events.append(&mut unowned);
                                Ok((raw_events, None))
                            })()
                        } else {
                            let view_frame = match current_stroke_view_frame.as_ref() {
                                Some(Ok(frame)) => *frame,
                                Some(Err(error)) => {
                                    conversion_error = Some(error.clone());
                                    break;
                                }
                                None => {
                                    conversion_error = Some(
                                        "current stroke view frame was not prepared".to_owned(),
                                    );
                                    break;
                                }
                            };
                            if self.canvas_scene.tool() == CanvasTool::Pen {
                                self.direct_input_tracker
                                    .direct_batch_to_events(
                                        batch,
                                        &self.project_journal_id,
                                        &self.active_session_id,
                                        Some(&self.active_config_id),
                                        view_frame,
                                    )
                                    .map(|events| (events, None))
                            } else {
                                self.canvas_tool_gesture_tracker
                                    .direct_batch_to_tool_events(
                                        self.canvas_scene.tool(),
                                        batch,
                                        CanvasToolCaptureContext {
                                            session_id: &self.active_session_id,
                                            config_id: Some(&self.active_config_id),
                                            view_frame,
                                            scene: &self.canvas_scene,
                                            viewport: self.canvas_viewport,
                                        },
                                    )
                            }
                        };
                        match converted {
                            Ok(converted) => {
                                let (mut converted_events, intent) = converted;
                                if events.try_reserve(converted_events.len()).is_err() {
                                    conversion_error =
                                        Some("capture event allocation failed".to_owned());
                                    break;
                                }
                                events.append(&mut converted_events);
                                if let Some(intent) = intent {
                                    if tool_intents.try_reserve(1).is_err() {
                                        conversion_error =
                                            Some("canvas tool intent allocation failed".to_owned());
                                        break;
                                    }
                                    tool_intents.push(intent);
                                }
                                last_message_sequence = batch.message_sequence;
                            }
                            Err(error) => {
                                conversion_error =
                                    Some(format!("capture conversion failed: {error:?}"));
                                break;
                            }
                        }
                    }
                    ProbeRecord::Lifecycle(record)
                        if record.source == CaptureSource::DirectWin32Lifecycle
                            || record.kind == LifecycleEventKind::WindowFocusLost =>
                    {
                        self.direct_ui_pointer_owners
                            .observe_lifecycle(record.kind, record.pointer_id_raw);
                        self.canvas_tool_gesture_tracker
                            .cancel_pointer_id(record.pointer_id_raw);
                        match self.direct_input_tracker.on_direct_lifecycle(
                            record.kind,
                            record.pointer_id_raw,
                            record.app_observed_elapsed_ns,
                        ) {
                            Ok(mut converted) => {
                                if events.try_reserve(converted.len()).is_err() {
                                    conversion_error =
                                        Some("lifecycle event allocation failed".to_owned());
                                    break;
                                }
                                events.append(&mut converted);
                            }
                            Err(error) => {
                                conversion_error = Some(format!(
                                    "stroke interruption allocation failed: {error:?}"
                                ));
                                break;
                            }
                        }
                    }
                    ProbeRecord::MessageIssue {
                        message_sequence,
                        message_kind: Some(PointerMessageKind::Up),
                        pointer_id: Some(pointer_id),
                        ..
                    } if *message_sequence > prior_message_sequence
                        && self
                            .direct_ui_pointer_owners
                            .release_modal_pointer_id(*pointer_id) =>
                    {
                        last_message_sequence = *message_sequence;
                    }
                    _ => {}
                }
            }
        }
        if let Some(error) = conversion_error {
            self.mark_project_incomplete(error);
            return;
        }
        if events.is_empty() {
            self.last_project_message_sequence = last_message_sequence;
            self.apply_canvas_tool_intents(tool_intents);
            for action in pane_actions {
                self.dispatch_pane_action(action);
            }
            return;
        }
        if let Err(error) = self.apply_capture_preview_events(&events) {
            self.mark_project_incomplete(format!("canvas preview update failed: {error:?}"));
            return;
        }
        let batch_id = self.next_project_batch_id;
        let Some(next_batch_id) = self.next_project_batch_id.checked_add(1) else {
            self.mark_project_incomplete("project capture batch identifier exhausted".to_owned());
            return;
        };
        self.next_project_batch_id = next_batch_id;
        let result = self
            .project_writer
            .as_mut()
            .expect("project writer presence checked")
            .try_capture_batch(batch_id, events);
        match result {
            Ok(()) => {
                self.last_project_message_sequence = last_message_sequence;
                self.apply_canvas_tool_intents(tool_intents);
                for action in pane_actions {
                    self.dispatch_pane_action(action);
                }
            }
            Err(ProjectQueueError::Backpressure {
                batch_id,
                events,
                queued_samples,
            }) => {
                self.deferred_capture_batch = Some((batch_id, last_message_sequence, events));
                self.deferred_canvas_intents = tool_intents;
                self.deferred_pane_actions = pane_actions;
                self.probe_state
                    .borrow_mut()
                    .mark_project_writer_backpressure(queued_samples, 8);
                self.project_incomplete_reason = Some(
                    "project writer backpressure: input capture stopped and pending batch retained"
                        .to_owned(),
                );
                self.canvas_status = self.project_incomplete_reason.clone().unwrap_or_default();
            }
            Err(ProjectQueueError::Stopped {
                batch_id: stopped_batch_id,
                events,
            }) => {
                self.deferred_pane_actions.clear();
                let retained_events = events.len();
                let omitted_samples = direct_capture_sample_count(&events);
                self.discard_preview_capture_events(&events);
                self.deferred_canvas_intents.clear();
                self.retain_unwritten_capture_batch(stopped_batch_id, events);
                self.mark_project_incomplete(format!(
                    "project writer stopped during capture; batch {stopped_batch_id} had {retained_events} events and {omitted_samples} samples not accepted"
                ));
            }
            Err(ProjectQueueError::QueueFull | ProjectQueueError::WorkerStopped) => {
                self.deferred_pane_actions.clear();
                self.mark_project_incomplete(
                    "project writer command queue is unavailable".to_owned(),
                );
            }
        }
    }

    fn finish_project_writer(&mut self) -> Result<(), String> {
        if self.project_writer.is_none() {
            return Ok(());
        }
        self.project_generation = self.project_generation.saturating_add(1);
        self.cancel_stale_export();
        self.cancel_convert("Convert canceled when the project closed".to_owned());
        self.cancel_and_join_preparation_for_shutdown();
        self.process_pending_project_capture();
        let unfinished_direct_strokes = self.direct_input_tracker.active_stroke_count();
        if unfinished_direct_strokes > 0 {
            self.mark_project_incomplete(format!(
                "process shutdown with {unfinished_direct_strokes} direct stroke(s) lacking an observed native up; raw rows will be retained without a commit"
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while (self.deferred_capture_batch.is_some() || self.pending_correction.is_some())
            && Instant::now() < deadline
        {
            self.drain_project_writer_acks();
            self.retry_pending_correction();
            self.try_send_deferred_capture_batch();
            if self.deferred_capture_batch.is_some() || self.pending_correction.is_some() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        if self.pending_correction.take().is_some() {
            self.mark_project_incomplete(
                "shutdown stopped before the requested correction was confirmed saved".to_owned(),
            );
        }
        if let Some((batch_id, _, events)) = self.deferred_capture_batch.take() {
            let omitted_samples = direct_capture_sample_count(&events);
            let reason = format!(
                "shutdown timeout left capture batch {batch_id} unwritten ({} events, {omitted_samples} samples)",
                events.len()
            );
            self.mark_project_incomplete(reason);
        }
        let writer = self
            .project_writer
            .take()
            .ok_or_else(|| "project writer was already stopped".to_owned())?;
        let finalization_reason = match (
            self.project_incomplete_reason.clone(),
            self.project_recovery_note.clone(),
        ) {
            (Some(incomplete), Some(recovery)) => {
                Some(format!("{incomplete}; recovery: {recovery}"))
            }
            (Some(incomplete), None) => Some(incomplete),
            (None, Some(recovery)) => Some(recovery),
            (None, None) => None,
        };
        writer.finish(
            self.app_clock_origin.elapsed().as_nanos(),
            finalization_reason,
        )
    }

    fn project_finalization_reason(&self) -> Option<String> {
        match (
            self.project_incomplete_reason.clone(),
            self.project_recovery_note.clone(),
        ) {
            (Some(incomplete), Some(recovery)) => {
                Some(format!("{incomplete}; recovery: {recovery}"))
            }
            (Some(incomplete), None) => Some(incomplete),
            (None, Some(recovery)) => Some(recovery),
            (None, None) => None,
        }
    }

    fn process_read_only_project_pointer_input(&mut self) {
        let pending_len = self.probe_state.borrow().pending_records().len();
        let new_range = self.pending_record_cursor.take_new_range(pending_len);
        if new_range.is_empty() {
            return;
        }
        let prior_message_sequence = self.last_project_message_sequence;
        let client_origin = self.canvas_origin;
        let client_size = self.client_size;
        let direct_pane_layout = self.correction_pane_layout().ok();
        let view_frame = self.current_stroke_view_frame().unwrap_or_default();
        let mut tool_intents = Vec::new();
        let mut pane_actions = Vec::new();
        let mut last_message_sequence = prior_message_sequence;
        {
            let state = self.probe_state.borrow();
            for index in new_range {
                if state.pending_record_is_modal_owned(index) {
                    continue;
                }
                let record = &state.pending_records()[index];
                if let ProbeRecord::Lifecycle(lifecycle) = record
                    && lifecycle.kind != LifecycleEventKind::DirectPointerCaptureChanged
                    && lifecycle.pointer_id_raw.is_some_and(|pointer_id| {
                        self.direct_ui_pointer_owners
                            .has_modal_pointer_id(pointer_id)
                    })
                {
                    continue;
                }
                match record {
                    ProbeRecord::DirectPenHistory(batch)
                        if batch.message_sequence > prior_message_sequence =>
                    {
                        let (ui_route, completed_action) = route_direct_batch_to_correction_ui(
                            &mut self.direct_ui_pointer_owners,
                            batch,
                            client_origin,
                            client_size,
                            direct_pane_layout.as_ref(),
                        );
                        if ui_route == DirectUiPointerRoute::CapacityExceeded {
                            self.canvas_status =
                                "Read-only selection ownership limit reached; project bytes were not changed".to_owned();
                            last_message_sequence = batch.message_sequence;
                            continue;
                        }
                        if ui_route == DirectUiPointerRoute::ModalOwned {
                            last_message_sequence = batch.message_sequence;
                            continue;
                        }
                        if let Some(action) = completed_action {
                            if pane_actions.len() >= MAX_DEFERRED_PANE_ACTIONS
                                || pane_actions.try_reserve(1).is_err()
                            {
                                self.canvas_status =
                                    "Read-only pane action capacity reached; project bytes were not changed".to_owned();
                                last_message_sequence = batch.message_sequence;
                                continue;
                            }
                            pane_actions.push(action);
                        }
                        if ui_route != DirectUiPointerRoute::Unowned
                            && self.canvas_scene.tool() == CanvasTool::Select
                        {
                            match self
                                .canvas_tool_gesture_tracker
                                .direct_batch_to_tool_events(
                                    CanvasTool::Select,
                                    batch,
                                    CanvasToolCaptureContext {
                                        session_id: &self.active_session_id,
                                        config_id: None,
                                        view_frame,
                                        scene: &self.canvas_scene,
                                        viewport: self.canvas_viewport,
                                    },
                                ) {
                                Ok((_, Some(intent)))
                                    if matches!(
                                        &intent,
                                        CanvasToolIntent::SelectTarget(_)
                                            | CanvasToolIntent::SelectRegion(_)
                                    ) =>
                                {
                                    if tool_intents.try_reserve(1).is_ok() {
                                        tool_intents.push(intent);
                                    } else {
                                        self.canvas_status =
                                            "Read-only selection capacity reached; project bytes were not changed".to_owned();
                                    }
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    self.canvas_status =
                                        "Read-only selection could not be updated; project bytes were not changed".to_owned();
                                }
                            }
                        }
                        last_message_sequence = batch.message_sequence;
                    }
                    ProbeRecord::Lifecycle(record)
                        if record.source == CaptureSource::DirectWin32Lifecycle
                            || record.kind == LifecycleEventKind::WindowFocusLost =>
                    {
                        self.direct_ui_pointer_owners
                            .observe_lifecycle(record.kind, record.pointer_id_raw);
                        self.canvas_tool_gesture_tracker
                            .cancel_pointer_id(record.pointer_id_raw);
                    }
                    ProbeRecord::MessageIssue {
                        message_sequence,
                        message_kind: Some(PointerMessageKind::Up),
                        pointer_id: Some(pointer_id),
                        ..
                    } if *message_sequence > prior_message_sequence
                        && self
                            .direct_ui_pointer_owners
                            .release_modal_pointer_id(*pointer_id) =>
                    {
                        last_message_sequence = *message_sequence;
                    }
                    _ => {}
                }
            }
        }
        self.last_project_message_sequence = last_message_sequence;
        self.apply_canvas_tool_intents(tool_intents);
        for action in pane_actions {
            self.dispatch_pane_action(action);
        }
    }

    fn advance_async_close(&mut self, event_loop: &ActiveEventLoop) {
        if self.close_state == CloseState::Draining {
            if self.pending_convert.is_some()
                || self.provider_worker.is_some()
                || self.pending_export.is_some()
                || self.pending_correction.is_some()
                || self.deferred_capture_batch.is_some()
                || provider_protocol::provider_worker_threads_active()
            {
                return;
            }
            if self.read_only_project.is_some() {
                self.project_writer = None;
                self.close_state = CloseState::Complete;
                event_loop.exit();
                return;
            }
            let app_arrival_elapsed_ns = self.app_clock_origin.elapsed().as_nanos();
            let finalization_reason = self.project_finalization_reason();
            let Some(writer) = self.project_writer.as_mut() else {
                self.startup_error =
                    Some("project writer was unavailable during confirmed shutdown".to_owned());
                self.close_state = CloseState::Complete;
                event_loop.exit();
                return;
            };
            match writer.try_start_finish(app_arrival_elapsed_ns, finalization_reason) {
                Ok(()) => {
                    self.close_state = CloseState::FinishingProject;
                }
                Err(ProjectQueueError::QueueFull) => return,
                Err(ProjectQueueError::WorkerStopped | ProjectQueueError::Stopped { .. }) => {
                    self.project_finish_result =
                        Some(Err("project writer stopped before finalization".to_owned()));
                    self.close_state = CloseState::FinishingProject;
                }
                Err(ProjectQueueError::Backpressure { .. }) => return,
            }
        }

        if self.close_state != CloseState::FinishingProject {
            return;
        }
        let joined = self
            .project_writer
            .as_mut()
            .and_then(ProjectWriterHandle::join_if_finished);
        let Some(joined) = joined else {
            return;
        };
        if self.project_finish_result.is_none() {
            self.drain_project_writer_acks();
        }
        if self.project_finish_result.is_none() {
            self.complete_async_project_close(joined);
            event_loop.exit();
            return;
        }
        self.complete_async_project_close(joined);
        event_loop.exit();
    }

    fn complete_async_project_close(&mut self, joined: Result<(), String>) {
        if let Some(finish_result) = self.project_finish_result.take() {
            if let Err(error) = finish_result.and(joined) {
                self.startup_error = Some(format!("project journal remains partial: {error}"));
            }
        } else {
            let message = joined
                .err()
                .unwrap_or_else(|| "project writer stopped before confirming shutdown".to_owned());
            self.startup_error = Some(format!("project journal remains partial: {message}"));
        }
        self.project_writer = None;
        self.close_state = CloseState::Complete;
    }

    fn cancel_and_join_preparation_for_shutdown(&mut self) {
        let Some(mut pending) = self.pending_convert.take() else {
            return;
        };
        if let PendingConvertPhase::Preparing { task, .. } = &mut pending.phase {
            // Shutdown runs after Winit has exited; retain and join the single
            // bounded CPU-preparation worker rather than detaching its handle.
            task.cancel_and_join();
        } else if convert_phase_is_persisting(&pending.phase) {
            self.pending_convert = Some(pending);
        }
    }

    fn stop_wintab_after_output_failure(&mut self) {
        if self.capture_mode != CaptureMode::Wintab || self.wintab.borrow().close_requested() {
            return;
        }
        let mut state = self.probe_state.borrow_mut();
        self.wintab
            .borrow_mut()
            .request_close_after_storage_limit(&mut state);
        self.wintab
            .borrow_mut()
            .close_after_stop_request(&mut state);
        drop(state);
        self.drain_wintab_control_notifications();
    }

    fn current_stroke_view_frame(&self) -> Result<StrokeViewFrame, String> {
        let origin = self
            .canvas_origin
            .ok_or_else(|| "client screen origin has not been established".to_owned())?;
        self.canvas_viewport
            .stroke_view_frame(origin, self.canvas_dpi_scale_factor)
            .map_err(|error| format!("invalid current canvas transform: {error:?}"))
    }
}

fn cleanup_empty_project_dialog_directories(
    directories: &user_data::AppDirectories,
    projects_directory_created: bool,
    app_root_created: bool,
) {
    if projects_directory_created {
        let _ = std::fs::remove_dir(&directories.projects);
    }
    if app_root_created {
        let _ = std::fs::remove_dir(&directories.root);
    }
}

fn raw_window_hwnd(window: &Window) -> Option<isize> {
    let handle = window.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

fn raw_client_screen_origin(window: &Window) -> Option<CanvasOrigin> {
    let hwnd = raw_window_hwnd(window)? as windows_sys::Win32::Foundation::HWND;
    let mut origin = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    // SAFETY: hwnd is the live Winit Win32 window, and origin is valid
    // writable POINT storage. The result is an exact client-to-screen offset.
    if unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin) } == 0 {
        return None;
    }
    Some(CanvasOrigin {
        x_screen_px: i64::from(origin.x),
        y_screen_px: i64::from(origin.y),
    })
}

fn direct_capture_sample_count(events: &[DirectCaptureEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, DirectCaptureEvent::PhysicalSample(_)))
        .count()
}

fn convert_preparation_message(error: ConvertPreparationError) -> &'static str {
    match error {
        ConvertPreparationError::Cancelled => "Convert preparation was canceled",
        ConvertPreparationError::InvalidSelection => "Select one valid region before Convert",
        ConvertPreparationError::UnsupportedSource => {
            "Convert requires committed Direct strokes with valid captured frames"
        }
        ConvertPreparationError::OversizedInput => {
            "Convert input exceeds the fixed raster or provider request cap"
        }
        ConvertPreparationError::RequestRejected => "Convert request was rejected by M4 validation",
        ConvertPreparationError::RasterRejected => {
            "Convert could not produce a valid canonical raster for this region"
        }
        ConvertPreparationError::AllocationFailed => {
            "Convert could not allocate its bounded preparation buffers"
        }
    }
}

fn capture_state(summary: ProbeSummary) -> String {
    if summary.storage_limit.is_some() {
        return match summary.storage_limit {
            Some(StorageLimit::Records) => "CAPTURE INCOMPLETE: record cap reached".to_owned(),
            Some(StorageLimit::Samples) => "CAPTURE INCOMPLETE: sample cap reached".to_owned(),
            Some(StorageLimit::NativeHistory) => {
                "CAPTURE INCOMPLETE: per-history native cap exceeded".to_owned()
            }
            Some(StorageLimit::Allocation) => {
                "CAPTURE INCOMPLETE: record allocation failed".to_owned()
            }
            Some(StorageLimit::ProjectWriter) => {
                "CAPTURE INCOMPLETE: project writer backpressure".to_owned()
            }
            Some(StorageLimit::ProjectIncomplete) => {
                "CAPTURE INCOMPLETE: project or canvas failure".to_owned()
            }
            Some(StorageLimit::Multiple) => "CAPTURE INCOMPLETE: multiple caps reached".to_owned(),
            None => unreachable!(),
        };
    }

    if summary.capture_mode == CaptureMode::Wintab {
        return match summary.wintab_status {
            WintabStatus::NotSelected => "CAPTURE UNAVAILABLE: Wintab mode not selected".to_owned(),
            WintabStatus::Loading => "Wintab context initializing; no fallback selected".to_owned(),
            WintabStatus::Available => {
                "Wintab context open; CT430 compatibility unverified".to_owned()
            }
            WintabStatus::Partial => {
                "WINTAB PARTIAL: inspect issue/queue; CT430 compatibility unverified".to_owned()
            }
            WintabStatus::Unavailable => {
                format!(
                    "CAPTURE UNAVAILABLE: Wintab ({:?})",
                    summary.latest_wintab_issue
                )
            }
        };
    }

    if !summary.pointer_api_available {
        return match summary.pointer_api_issue {
            Some(issue) => format!("CAPTURE UNAVAILABLE: {issue:?}"),
            None => "CAPTURE UNAVAILABLE: pointer API status not established".to_owned(),
        };
    }

    match summary.storage_limit {
        Some(StorageLimit::Records) => "CAPTURE INCOMPLETE: record cap reached".to_owned(),
        Some(StorageLimit::Samples) => "CAPTURE INCOMPLETE: sample cap reached".to_owned(),
        Some(StorageLimit::NativeHistory) => {
            "CAPTURE INCOMPLETE: per-history native cap exceeded".to_owned()
        }
        Some(StorageLimit::Allocation) => "CAPTURE INCOMPLETE: record allocation failed".to_owned(),
        Some(StorageLimit::ProjectWriter) => {
            "CAPTURE INCOMPLETE: project writer backpressure".to_owned()
        }
        Some(StorageLimit::ProjectIncomplete) => {
            "CAPTURE INCOMPLETE: project or canvas failure".to_owned()
        }
        Some(StorageLimit::Multiple) => "CAPTURE INCOMPLETE: multiple caps reached".to_owned(),
        None if summary.incomplete_batches > 0 => {
            format!(
                "CAPTURE INCOMPLETE: {} message batches",
                summary.incomplete_batches
            )
        }
        None => "in-memory capture active".to_owned(),
    }
}

fn timing_state(summary: ProbeSummary) -> String {
    if summary.capture_mode == CaptureMode::Wintab {
        return match summary.wintab_packet_time_mode {
            Some(WintabPacketTimeMode::AbsoluteSystemTime) => {
                "Wintab pkTime preserved as raw absolute system-time; app clock separate".to_owned()
            }
            Some(WintabPacketTimeMode::RelativeMilliseconds) => {
                "Wintab pkTime preserved as raw relative milliseconds; app clock separate"
                    .to_owned()
            }
            None => "Wintab packet time mode not established; app clock separate".to_owned(),
        };
    }

    match (summary.qpc_frequency_hz, summary.qpc_frequency_issue) {
        (Some(frequency), _) if summary.qpc_counter_failures > 0 => format!(
            "TIMING WARNING: QPC frequency {frequency} Hz; hook counter failed for {} batch(es)",
            summary.qpc_counter_failures
        ),
        (Some(frequency), _) => format!("QPC frequency {frequency} Hz"),
        (None, Some(issue)) => format!("TIMING WARNING: QPC frequency unavailable ({issue:?})"),
        (None, None) => "TIMING WARNING: QPC frequency not established".to_owned(),
    }
}

fn latest_startup_issue_label(summary: ProbeSummary) -> String {
    summary
        .latest_startup_issue
        .map(|issue| format!("{issue:?}"))
        .unwrap_or_else(|| "none".to_owned())
}

impl ApplicationHandler for ProbeApp {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        let now = Instant::now();
        let (wait_start, requested_resume) = match cause {
            StartCause::ResumeTimeReached {
                start,
                requested_resume,
            } => (Some(start), Some(requested_resume)),
            StartCause::WaitCancelled {
                start,
                requested_resume,
            } => (Some(start), requested_resume),
            StartCause::Init | StartCause::Poll => return,
        };
        let elapsed = |instant: Instant| {
            instant
                .checked_duration_since(self.app_clock_origin)
                .map(|duration| duration.as_nanos())
        };
        let wake_lateness_ns = requested_resume
            .and_then(|requested| now.checked_duration_since(requested))
            .map(|duration| duration.as_nanos());
        if !wake_lateness_ns.is_some_and(|lateness| lateness >= EVENT_LOOP_WAKE_MARKER_THRESHOLD_NS)
        {
            return;
        }
        self.record_application_lifecycle(
            LifecycleEventKind::EventLoopWake,
            None,
            wait_start.and_then(elapsed),
            requested_resume.and_then(elapsed),
            wake_lateness_ns,
        );
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        {
            let mut state = self.probe_state.borrow_mut();
            state.expire_public_dispatch_candidate();
            state.enter_winit_callback();
        }
        if self.window.is_some() {
            self.probe_state.borrow_mut().leave_winit_callback();
            return;
        }

        let attributes = Window::default_attributes()
            .with_title(STATUS)
            .with_min_inner_size(PhysicalSize::new(960, 720));
        match event_loop.create_window(attributes) {
            Ok(window) => {
                let size = window.inner_size();
                self.client_size = Some((size.width, size.height));
                let hwnd = raw_window_hwnd(&window).unwrap_or(0);
                let dpi_scale_factor = window.scale_factor();
                self.window = Some(window);
                self.pane_text_measurements.clear();
                self.pane_text_measurements
                    .set_hwnd((hwnd != 0).then_some(hwnd));
                if let Some(origin) = self.window.as_ref().and_then(raw_client_screen_origin) {
                    self.canvas_origin = Some(origin);
                    self.canvas_dpi_scale_factor = dpi_scale_factor;
                    if self.read_only_project.is_none() {
                        self.canvas_scene
                            .set_session_origin(&self.active_session_id, origin);
                        for metadata in startup_canvas_origin_metadata(
                            &self.active_session_id,
                            origin,
                            self.app_clock_origin.elapsed().as_nanos(),
                        ) {
                            let result = self
                                .project_writer
                                .as_mut()
                                .map(|writer| writer.try_metadata(metadata))
                                .unwrap_or(Err(ProjectQueueError::WorkerStopped));
                            if let Err(error) = result {
                                self.mark_project_incomplete(format!(
                                    "could not queue canvas-origin metadata: {error:?}"
                                ));
                                break;
                            }
                        }
                    }
                }
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
                self.last_title = Some(STATUS.to_owned());
                self.last_title_update = Some(Instant::now());
                if self.capture_mode == CaptureMode::Wintab {
                    match WintabControlObserver::install(
                        hwnd,
                        WT_DEFBASE,
                        self.app_clock_origin,
                        Arc::clone(&self.wintab_control_pending),
                    ) {
                        Ok(observer) => {
                            self.wintab_control_observer = Some(observer);
                            self.wintab
                                .borrow_mut()
                                .open_context(hwnd, &mut self.probe_state.borrow_mut());
                            if let Some(message_base) = self.wintab.borrow().message_base_raw()
                                && let Some(observer) = self.wintab_control_observer.as_ref()
                            {
                                observer.set_message_base(message_base);
                            }
                            // WTOpen can synchronously send WT_CTXOPEN and the
                            // initial overlap notification. Drain those before
                            // returning to the queued message loop, so a valid
                            // first packet is not held behind the safety signal.
                            self.drain_wintab_control_notifications();
                            if self.wintab.borrow().close_requested() {
                                let mut state = self.probe_state.borrow_mut();
                                self.wintab
                                    .borrow_mut()
                                    .close_after_stop_request(&mut state);
                                drop(state);
                                self.drain_wintab_control_notifications();
                            }
                        }
                        Err(win32_error) => {
                            self.wintab
                                .borrow_mut()
                                .report_control_observer_install_failure(
                                    hwnd,
                                    win32_error,
                                    &mut self.probe_state.borrow_mut(),
                                );
                        }
                    }
                }
                println!("{STATUS}");
                println!("{CONVERT_POLICY}");
                println!("{STORAGE_POLICY}");
                if !self.write_runtime_metadata() || !self.flush_pending_records() {
                    self.stop_wintab_after_output_failure();
                    event_loop.exit();
                }
            }
            Err(error) => {
                let message = format!("could not create the M1 diagnostic window: {error}");
                eprintln!("{message}");
                self.record_lifecycle_issue(
                    LifecycleEventKind::WindowInitializationFailed,
                    message.clone(),
                );
                self.startup_error = Some(message);
                event_loop.exit();
            }
        }
        self.probe_state.borrow_mut().leave_winit_callback();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.probe_state.borrow_mut().enter_winit_callback();
        if self.window.as_ref().map(Window::id) != Some(window_id) {
            self.probe_state.borrow_mut().leave_winit_callback();
            return;
        }
        let modal_focus_result = if let WindowEvent::Focused(focused) = &event {
            self.modal_native_observer
                .as_mut()
                .map(|observer| observer.consume_focus_callback(*focused))
        } else {
            None
        };
        let modal_focus_callback = matches!(modal_focus_result, Some(Ok(true) | Err(())));
        if matches!(modal_focus_result, Some(Err(()))) {
            self.mark_project_incomplete(
                "modal focus callback order could not be matched; canonical capture stopped"
                    .to_owned(),
            );
        }
        if !modal_window_event_is_observable(self.owned_dialog_open, &event) {
            self.probe_state.borrow_mut().leave_winit_callback();
            return;
        }

        let allow_during_close_save = matches!(
            &event,
            WindowEvent::CloseRequested
                | WindowEvent::RedrawRequested
                | WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
        );
        if self.close_state == CloseState::Draining
            || self.close_state == CloseState::FinishingProject
            || self.close_state == CloseState::Complete
            || (self.close_state == CloseState::AwaitingCorrectionSave && !allow_during_close_save)
        {
            self.probe_state.borrow_mut().leave_winit_callback();
            return;
        }

        if !self.owned_dialog_open {
            self.drain_wintab_control_notifications();
            self.process_pending_project_capture();
        }

        if !modal_focus_callback {
            self.record_public_window_event(&event);
        }

        match event {
            WindowEvent::CloseRequested => {
                self.request_close();
            }
            WindowEvent::Focused(focused) => {
                if modal_focus_callback {
                    // The native observer matched this delayed Winit callback
                    // to a focus transition emitted by the nested modal pump.
                    // Keep logical focus, IME composition, drafts, and canvas
                    // gesture state untouched.
                    self.focused = Some(focused);
                } else if self.owned_dialog_open {
                    // Observe the physical focus callback for diagnostics while
                    // preserving logical text focus, IME composition, drafts,
                    // and canvas gestures during the owned modal lifetime.
                    self.focused = Some(focused);
                } else if !focused {
                    self.focused = Some(focused);
                    self.correction_mouse_selecting = false;
                    self.alt_graph_active = false;
                    if let Some(session) = self.correction_session.as_mut() {
                        session.on_focus_lost();
                    }
                    if self.has_active_ime_preedit() {
                        self.correction_panel_status =
                            "IME composition remains unsaved after focus loss; refocus to finish it or press Escape to explicitly cancel it.".to_owned();
                    }
                    if let Some(window) = self.window.as_ref() {
                        window.set_ime_allowed(false);
                    }
                    self.canvas_tool_gesture_tracker.cancel_all();
                    let canceled = cancel_mouse_canvas_gestures(
                        &mut self.canvas_cursor_client,
                        &mut self.canvas_selection_drag_start,
                        &mut self.canvas_move_drag_start,
                        &mut self.canvas_pan_drag_last,
                    );
                    self.canvas_scene.set_selection_rect(None);
                    if canceled {
                        self.canvas_status =
                            "Mouse canvas drag canceled on focus loss; no edit was written"
                                .to_owned();
                    }
                } else {
                    self.focused = Some(focused);
                    if self.correction_focus.is_text_field()
                        && let Some(window) = self.window.as_ref()
                    {
                        window.set_ime_allowed(true);
                        self.update_ime_cursor_area();
                    }
                }
                if !modal_focus_callback {
                    self.record_application_lifecycle(
                        if focused {
                            LifecycleEventKind::WindowFocusGained
                        } else {
                            LifecycleEventKind::WindowFocusLost
                        },
                        None,
                        None,
                        None,
                        None,
                    );
                }
                self.refresh_title();
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
                println!("window focus changed: {focused}");
            }
            WindowEvent::Resized(size) => {
                self.client_size = Some((size.width, size.height));
                self.observe_canvas_window_frame(None);
                self.refresh_title();
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
                println!("window resized: {}x{}", size.width, size.height);
            }
            WindowEvent::Moved(_) => {
                self.observe_canvas_window_frame(None);
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.pane_text_measurements.clear();
                self.observe_canvas_window_frame(Some(scale_factor));
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                let readonly_view = self.read_only_project.is_some();
                let canvas_source_label = if readonly_view {
                    "read-only UI pointer selection"
                } else {
                    match self.capture_mode {
                        CaptureMode::DirectWmPointer => "Direct WM_POINTER",
                        CaptureMode::Wintab => "explicit Wintab; canvas adapter unavailable",
                    }
                };
                let canvas_interaction_help = if readonly_view {
                    "read-only: selection and pan are available; editing and Convert are disabled"
                } else {
                    "Ctrl+Z/Y undo/redo | arrows move selected"
                };
                match self.correction_pane_layout() {
                    Ok(side_pane) => {
                        if let Some(window) = self.window.as_ref()
                            && let Err(error) = paint_gdi_with_side_pane(
                                window,
                                &self.canvas_scene,
                                self.canvas_viewport,
                                &format!(
                                    "{} | input {} | zoom {:.0}% pan {:.0},{:.0} | {}",
                                    self.canvas_status,
                                    canvas_source_label,
                                    self.canvas_viewport.zoom() * 100.0,
                                    self.canvas_viewport.pan().0,
                                    self.canvas_viewport.pan().1,
                                    canvas_interaction_help,
                                ),
                                &side_pane.lines,
                            )
                        {
                            self.startup_error = Some(format!("canvas repaint failed: {error}"));
                            self.record_lifecycle_issue(
                                LifecycleEventKind::WindowInitializationFailed,
                                format!("canvas repaint failed: {error}"),
                            );
                        }
                    }
                    Err(error) => {
                        let message = format!("correction pane text measurement failed: {error}");
                        self.startup_error = Some(message.clone());
                        self.correction_panel_status =
                            "Pane measurement is unavailable; correction controls are paused."
                                .to_owned();
                        self.record_lifecycle_issue(
                            LifecycleEventKind::WindowInitializationFailed,
                            message,
                        );
                        if let Some(window) = self.window.as_ref() {
                            let _ = paint_gdi_with_side_pane(
                                window,
                                &self.canvas_scene,
                                self.canvas_viewport,
                                &self.correction_panel_status,
                                &[],
                            );
                        }
                    }
                }
                #[cfg(test)]
                if self.read_only_project.is_some()
                    && let Some(observed) = self.read_only_gui_observed.as_ref()
                {
                    let observation_code = self.read_only_project.as_ref().map_or(0, |project| {
                        let reason_code = match project.reason {
                            journal::ReadOnlyProjectReason::ReadOnlyLease => 50,
                            journal::ReadOnlyProjectReason::StartupWriteFailure => 60,
                            journal::ReadOnlyProjectReason::StorageCapacity(
                                JournalStorageLimit::RecordCount,
                            ) => 10,
                            journal::ReadOnlyProjectReason::StorageCapacity(
                                JournalStorageLimit::FileBytes,
                            ) => 20,
                            journal::ReadOnlyProjectReason::StorageCapacity(
                                JournalStorageLimit::LineBytes,
                            ) => 30,
                            journal::ReadOnlyProjectReason::LegacyMigrationCapacity(
                                JournalStorageLimit::RecordCount,
                            ) => 40,
                            journal::ReadOnlyProjectReason::LegacyMigrationCapacity(
                                JournalStorageLimit::FileBytes,
                            ) => 41,
                            journal::ReadOnlyProjectReason::LegacyMigrationCapacity(
                                JournalStorageLimit::LineBytes,
                            ) => 42,
                        };
                        let disposition_code = match &project.snapshot_disposition {
                            journal::SnapshotDisposition::Used => 1,
                            journal::SnapshotDisposition::Missing => 2,
                            journal::SnapshotDisposition::Rejected(_) => 3,
                        };
                        reason_code + disposition_code
                    });
                    observed.store(observation_code, Ordering::Release);
                    event_loop.exit();
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if self.controlled_stall.observe_operator_key(
                    &event.physical_key,
                    event.state,
                    event.repeat,
                ) =>
            {
                println!(
                    "F9 accepted: starting the requested {} ms controlled UI stall during capture.",
                    self.controlled_stall.duration_ms.unwrap_or_default()
                );
                if !self.run_controlled_stall_if_requested(event_loop) {
                    self.probe_state.borrow_mut().leave_winit_callback();
                    return;
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.logical_key == Key::Named(NamedKey::AltGraph) {
                    self.alt_graph_active = event.state == ElementState::Pressed;
                }
                if !self.handle_focused_text_key(&event) {
                    self.handle_canvas_key(&event);
                }
            }
            WindowEvent::Ime(ime) => self.handle_ime_event(ime),
            WindowEvent::ModifiersChanged(modifiers) => {
                self.canvas_modifiers = modifiers.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let cursor = (position.x, position.y);
                self.canvas_cursor_client = Some(cursor);
                if self.correction_mouse_selecting {
                    if let (Some(anchor), Some(caret)) = (
                        self.correction_mouse_selection_anchor,
                        self.correction_text_caret_at(cursor),
                    ) {
                        self.focused_select_graphemes(anchor, caret);
                    }
                } else if self.canvas_pan_drag_last.is_some() {
                    self.update_canvas_pan_drag(cursor);
                } else if self.canvas_move_drag_start.is_some() {
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                } else if let Some(start) = self.canvas_selection_drag_start {
                    self.canvas_scene
                        .set_selection_rect(CanvasRect::normalized(start, cursor).ok());
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.canvas_cursor_client = None;
                self.canvas_pan_drag_last = None;
                self.canvas_selection_drag_start = None;
                self.correction_mouse_selecting = false;
                if self.canvas_move_drag_start.take().is_some() {
                    self.canvas_status =
                        "Move cancelled when the cursor left the canvas; no edit was written"
                            .to_owned();
                }
                self.canvas_scene.set_selection_rect(None);
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let window_hwnd = self.window.as_ref().and_then(raw_window_hwnd);
                let origin =
                    self.probe_state
                        .borrow()
                        .public_mouse_input_origin(window_hwnd, state, button);
                let modal_pointer =
                    modal_mouse_input_is_owned(&self.direct_ui_pointer_owners, origin);
                let (has_active_canvas_pointer, has_pending_direct_action, targets_pane_action) =
                    if self.capture_mode == CaptureMode::DirectWmPointer
                        && matches!(
                            origin,
                            MouseMessageOrigin::PenPromoted { .. }
                                | MouseMessageOrigin::TouchPromoted { .. }
                        )
                    {
                        let active_canvas_pointer =
                            self.direct_ui_pointer_owners.has_active_canvas_pointer()
                                || modal_pointer;
                        let pending_direct_action =
                            self.direct_ui_pointer_owners.has_pending_direct_action();
                        let targets_pane_action =
                            self.winit_mouse_input_targets_pane_action(button, state);
                        (
                            active_canvas_pointer,
                            pending_direct_action,
                            targets_pane_action,
                        )
                    } else {
                        (false, false, false)
                    };
                let should_process = should_process_winit_mouse_input(
                    self.capture_mode,
                    origin,
                    has_active_canvas_pointer,
                    has_pending_direct_action,
                    targets_pane_action,
                );
                match origin {
                    MouseMessageOrigin::PenPromoted { cursor_id }
                    | MouseMessageOrigin::TouchPromoted { cursor_id }
                        if state == ElementState::Released =>
                    {
                        self.direct_ui_pointer_owners
                            .consume_modal_mouse_suppression(cursor_id);
                    }
                    MouseMessageOrigin::PenPromoted { .. }
                    | MouseMessageOrigin::TouchPromoted { .. }
                    | MouseMessageOrigin::Unknown => {}
                }
                if !modal_pointer
                    && should_process
                    && !self.handle_correction_mouse_button(button, state)
                {
                    self.handle_canvas_mouse_button(button, state);
                }
            }
            WindowEvent::MouseWheel { delta, .. } if !self.handle_correction_pane_wheel(&delta) => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, vertical) => f64::from(vertical),
                    MouseScrollDelta::PixelDelta(position) => position.y / 120.0,
                };
                if let Some((anchor_x, anchor_y)) = self.canvas_cursor_client {
                    self.interrupt_active_canvas_strokes(
                        StrokeInterruptionReason::CanvasViewTransformChanged,
                    );
                    if let Err(error) =
                        self.canvas_viewport
                            .zoom_about(anchor_x, anchor_y, 1.1_f64.powf(steps))
                    {
                        self.canvas_status = format!("Zoom failed: {error:?}");
                    } else {
                        self.note_convert_view_change();
                    }
                    if let Some(window) = self.window.as_ref() {
                        window.request_redraw();
                    }
                }
            }
            WindowEvent::MouseWheel { .. } => {}
            _ => {}
        }
        self.probe_state.borrow_mut().leave_winit_callback();
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        device_id: winit::event::DeviceId,
        event: DeviceEvent,
    ) {
        self.probe_state.borrow_mut().enter_winit_callback();
        if self.close_state != CloseState::Open || self.owned_dialog_open {
            self.probe_state.borrow_mut().leave_winit_callback();
            return;
        }
        match event {
            DeviceEvent::Added => self.record_application_lifecycle(
                LifecycleEventKind::InputDeviceAdded,
                Some(format!("{device_id:?}")),
                None,
                None,
                None,
            ),
            DeviceEvent::Removed => self.record_application_lifecycle(
                LifecycleEventKind::InputDeviceRemoved,
                Some(format!("{device_id:?}")),
                None,
                None,
                None,
            ),
            _ => {}
        }
        self.probe_state.borrow_mut().leave_winit_callback();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !modal_canonical_capture_permitted(self.owned_dialog_open) {
            return;
        }
        if self.close_state == CloseState::Open && !self.owned_dialog_open {
            self.process_pending_project_capture();
        } else {
            self.drain_project_writer_acks();
            self.retry_pending_correction();
            self.try_send_deferred_capture_batch();
        }
        self.poll_convert();
        self.poll_export_worker();
        if self.close_state == CloseState::Draining
            || self.close_state == CloseState::FinishingProject
        {
            self.advance_async_close(event_loop);
        }
        if self.close_state != CloseState::Open && self.close_state != CloseState::Complete {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(10),
            ));
        }
        {
            let mut state = self.probe_state.borrow_mut();
            state.expire_public_dispatch_candidate();
            state.enter_winit_callback();
            if self.capture_mode == CaptureMode::Wintab && !state.can_capture() {
                self.wintab
                    .borrow_mut()
                    .request_close_after_storage_limit(&mut state);
            }
        }
        self.drain_wintab_control_notifications();
        if self.capture_mode == CaptureMode::Wintab && self.wintab.borrow().close_requested() {
            let mut state = self.probe_state.borrow_mut();
            self.wintab
                .borrow_mut()
                .close_after_stop_request(&mut state);
        }
        self.drain_wintab_control_notifications();
        self.refresh_title();
        if self.close_state == CloseState::Open
            && let Some(last_update) = self.last_title_update
        {
            event_loop
                .set_control_flow(ControlFlow::WaitUntil(last_update + TITLE_REFRESH_INTERVAL));
        }
        if !self.flush_pending_records() {
            self.stop_wintab_after_output_failure();
            event_loop.exit();
        }
        self.advance_modal_observer();
        self.advance_poisoned_close_recovery();
        self.retry_deferred_owned_modal_request();
        self.probe_state.borrow_mut().leave_winit_callback();
    }
}

fn run_window(options: RunOptions) -> Result<(), Box<dyn Error>> {
    let provider_config_path_text = options
        .provider_config_path
        .as_deref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let provider_id_text = options.provider_selection_id.clone().unwrap_or_default();
    let capture_mode = options.capture_mode;
    let app_clock_origin = Instant::now();
    let session_started_unix_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let requested_session_id = format!("session-{session_started_unix_ns}-{}", process::id());
    let requested_config_id = format!("config-{requested_session_id}");
    let mut active_session_id = requested_session_id.clone();
    let mut active_config_id = requested_config_id.clone();
    let mut project_path = options.project_path.clone();
    let mut metadata = options.metadata;
    metadata.insert("session_id".to_owned(), active_session_id.clone());
    metadata.insert(
        "schema_version".to_owned(),
        journal::JOURNAL_SCHEMA_VERSION.to_string(),
    );
    metadata.insert(
        "project_path".to_owned(),
        project_path.display().to_string(),
    );
    metadata.insert("app_name".to_owned(), "LassoInk minimal canvas".to_owned());
    metadata.insert(
        "app_version".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    metadata.insert(
        "capture_mode".to_owned(),
        capture_mode_label(capture_mode).to_owned(),
    );
    metadata.insert(
        "capture_mode_declared".to_owned(),
        match capture_mode {
            CaptureMode::DirectWmPointer => "direct",
            CaptureMode::Wintab => "wintab",
        }
        .to_owned(),
    );
    metadata.insert(
        "canvas_capture_source_status".to_owned(),
        match capture_mode {
            CaptureMode::DirectWmPointer => {
                "Direct WM_POINTER/GetPointerPenInfoHistory selected for this session; owner-tested supported setup requires Windows Ink ON; this session is not hardware qualification"
            }
            CaptureMode::Wintab => {
                "Wintab explicitly selected for diagnostics; canvas adapter unavailable and no fallback is used"
            }
        }
        .to_owned(),
    );
    metadata.insert(
        "device_model_declared".to_owned(),
        "XP-Pen Deco Fun XS / CT430 (owner-declared target)".to_owned(),
    );
    metadata.insert(
        "windows_ink_state_source".to_owned(),
        "owner declaration".to_owned(),
    );
    metadata.insert(
        "tablet_profile_source".to_owned(),
        "owner declaration".to_owned(),
    );
    metadata.insert(
        "runtime_os_family".to_owned(),
        std::env::consts::OS.to_owned(),
    );
    metadata.insert(
        "runtime_architecture".to_owned(),
        std::env::consts::ARCH.to_owned(),
    );
    metadata.insert("winit_version".to_owned(), "0.30.13".to_owned());
    metadata.insert("windows_sys_version".to_owned(), "0.52.0".to_owned());
    metadata.insert(
        "build_git_sha".to_owned(),
        env!("LASSOINK_BUILD_GIT_SHA").to_owned(),
    );
    metadata.insert(
        "build_tree_dirty".to_owned(),
        env!("LASSOINK_BUILD_TREE_DIRTY").to_owned(),
    );
    metadata.insert("build_id".to_owned(), env!("LASSOINK_BUILD_ID").to_owned());
    metadata.insert(
        "build_target".to_owned(),
        env!("LASSOINK_BUILD_TARGET").to_owned(),
    );
    metadata.insert(
        "build_profile".to_owned(),
        env!("LASSOINK_BUILD_PROFILE").to_owned(),
    );
    metadata.insert(
        "build_rustc".to_owned(),
        env!("LASSOINK_BUILD_RUSTC").to_owned(),
    );
    metadata.insert(
        "binary_sha256".to_owned(),
        std::env::var("LASSOINK_BINARY_SHA256")
            .unwrap_or_else(|_| "unknown;run through the owner runner for SHA256".to_owned()),
    );
    metadata.insert(
        "session_started_unix_ns".to_owned(),
        session_started_unix_ns.to_string(),
    );
    metadata.insert(
        "clock_contract".to_owned(),
        "PerformanceCount and hook QueryPerformanceCounter are same-QPC counts; age is message-receipt-to-hook only; dwTime, Wintab pkTime, and app Instant remain separate".to_owned(),
    );
    metadata.insert(
        "sample_validation_policy".to_owned(),
        "invalid type, pointer-ID attribution, missing pressure mask, or out-of-range pressure are excluded from valid direct pen metrics; raw rows remain".to_owned(),
    );
    metadata.insert(
        "dedup_policy".to_owned(),
        "raw rows are never removed; exact repeated history fingerprints are counted and skipped in derived direct QPC interval and pressure distribution metrics"
            .to_owned(),
    );
    metadata.insert("process_cpu_scope".to_owned(), PROCESS_CPU_SCOPE.to_owned());
    metadata.insert(
        "controlled_stall_trigger".to_owned(),
        "operator presses non-repeating F9 after the capture window is running; no startup pause"
            .to_owned(),
    );
    metadata.insert(
        "controlled_stall_requested_ms".to_owned(),
        options
            .controlled_stall_ms
            .map_or_else(|| "not-requested".to_owned(), |value| value.to_string()),
    );
    metadata.insert(
        "event_loop_wake_marker_threshold_ns".to_owned(),
        EVENT_LOOP_WAKE_MARKER_THRESHOLD_NS.to_string(),
    );
    metadata.insert(
        "hardware_gate_status".to_owned(),
        "Owner-reported Gate 0 PROVISIONAL PASS for Direct WM_POINTER with Windows Ink ON; criterion-8 callback/query CPU cost and physical pen-to-display latency remain partial and nonblocking; this session is not hardware qualification".to_owned(),
    );
    let process_cpu_start = process_cpu_snapshot(app_clock_origin);

    let mut project_recovery_note = None;
    let mut read_only_project = None;
    let mut project = None;
    if options.open_project {
        let source_path = project_path.clone();
        let candidate = JournalOpenCandidate::open(source_path.clone())?;
        let source_schema_version = candidate.schema_version();
        if !matches!(
            source_schema_version,
            journal::JOURNAL_SCHEMA_VERSION | 1 | 2 | 3
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "project journal schema is unsupported",
            )
            .into());
        }
        let source_was_torn = candidate.recovered_truncated_final_record();
        let migration_destination = if source_schema_version == journal::JOURNAL_SCHEMA_VERSION {
            source_path.clone()
        } else {
            schema_four_project_path(&source_path)
        };
        let recovery_note = if source_was_torn {
            if source_schema_version == journal::JOURNAL_SCHEMA_VERSION {
                Some(active_project_recovery_note(&source_path))
            } else {
                Some(legacy_migration_recovery_note(
                    &source_path,
                    &migration_destination,
                    source_schema_version,
                ))
            }
        } else {
            None
        };
        metadata.insert("session_id".to_owned(), requested_session_id.clone());
        metadata.insert(
            "project_path".to_owned(),
            migration_destination.display().to_string(),
        );
        metadata.insert(
            "project_recovery_note".to_owned(),
            recovery_note.clone().unwrap_or_else(|| "none".to_owned()),
        );
        let startup = StartupSessionBatch {
            session_id: requested_session_id.clone(),
            started_at_unix_ns: session_started_unix_ns,
            config_id: Some(requested_config_id.clone()),
            provenance: if source_schema_version == journal::JOURNAL_SCHEMA_VERSION {
                "new process resumed an existing project; fresh Instant arrival epoch".to_owned()
            } else {
                "new process resumed a migrated project; fresh Instant arrival epoch".to_owned()
            },
            metadata: startup_metadata_rows(&metadata, &requested_session_id),
            preflight_only_metadata: startup_canvas_origin_reservations(&requested_session_id),
        };
        let source_snapshot_path = default_snapshot_path(&source_path);
        let opened = if source_schema_version == journal::JOURNAL_SCHEMA_VERSION {
            candidate.start_current_schema(&source_snapshot_path, startup)?
        } else {
            candidate.migrate_legacy_and_startup(
                migration_destination,
                &source_snapshot_path,
                startup,
            )?
        };
        match opened {
            ProjectStartupMode::Writable { path, writer } => {
                project_path = path;
                project_recovery_note = recovery_note;
                project = Some(*writer);
            }
            ProjectStartupMode::ReadOnly(readonly) => {
                project_path = readonly.path().to_path_buf();
                active_session_id = readonly.state.current_session_id.clone();
                active_config_id = readonly
                    .state
                    .session_epochs
                    .iter()
                    .rev()
                    .find(|stored| stored.epoch.session_id == active_session_id)
                    .and_then(|stored| stored.epoch.config_id.clone())
                    .or_else(|| readonly.header.config_id.clone())
                    .unwrap_or_default();
                metadata.insert("session_id".to_owned(), active_session_id.clone());
                metadata.insert(
                    "schema_version".to_owned(),
                    readonly.schema_version.to_string(),
                );
                metadata.insert(
                    "project_path".to_owned(),
                    project_path.display().to_string(),
                );
                project_recovery_note = None;
                read_only_project = Some(readonly);
            }
        }
    } else {
        metadata.insert("session_id".to_owned(), requested_session_id.clone());
        metadata.insert(
            "project_path".to_owned(),
            project_path.display().to_string(),
        );
        metadata.insert("project_recovery_note".to_owned(), "none".to_owned());
        let project_id = format!("project-{session_started_unix_ns}-{}", process::id());
        let initial_session_id = format!("project-initial-{project_id}");
        let header = JournalHeader {
            journal_id: project_id,
            session_id: initial_session_id,
            config_id: None,
            device_model_declared: metadata.get("device_model_declared").cloned(),
            tilt_supported_declared: Some(false),
        };
        let writer = JournalWriter::create_with_startup(
            project_path.clone(),
            header,
            StartupSessionBatch {
                session_id: requested_session_id.clone(),
                started_at_unix_ns: session_started_unix_ns,
                config_id: Some(requested_config_id.clone()),
                provenance: "new process created a project; fresh Instant arrival epoch".to_owned(),
                metadata: startup_metadata_rows(&metadata, &requested_session_id),
                preflight_only_metadata: startup_canvas_origin_reservations(&requested_session_id),
            },
        )?;
        project = Some(writer);
    }

    let local_convert_provider = if read_only_project.is_some() {
        None
    } else {
        options
            .provider_config_path
            .as_deref()
            .map(|path| {
                LocalConvertProviderV1::load(path, options.provider_selection_id.as_deref())
            })
            .transpose()?
    };
    let startup_state = project
        .as_ref()
        .map(JournalWriter::replay_state)
        .or_else(|| {
            read_only_project
                .as_ref()
                .map(|readonly| readonly.state.as_ref())
        })
        .ok_or_else(|| io::Error::other("project startup did not produce a replay state"))?;
    let project_header = project
        .as_ref()
        .map(JournalWriter::header)
        .or_else(|| read_only_project.as_ref().map(|readonly| &readonly.header))
        .ok_or_else(|| io::Error::other("project startup did not produce a journal header"))?;
    let project_journal_id = project_header.journal_id.clone();
    let canvas_scene = {
        let mut scene =
            CanvasScene::from_journal(startup_state, canvas::PROVISIONAL_DIRECT_SOURCE_API)
                .map_err(|error| {
                    io::Error::other(format!("could not build project canvas: {error:?}"))
                })?;
        if read_only_project.is_some() {
            scene.set_tool(CanvasTool::Select);
        }
        scene
    };
    let initial_correction_session = startup_state
        .recognition_projections
        .last()
        .map(|stored| CorrectionSession::open(startup_state, &stored.projection.projection_id))
        .transpose()
        .map_err(|_| io::Error::other("could not open the latest stored correction projection"))?;
    let initial_correction_status = if let Some(readonly) = read_only_project.as_ref() {
        read_only_project_status(readonly)
    } else if initial_correction_session.is_some() {
        "Stored projection opened; no correction draft is pending.".to_owned()
    } else {
        String::new()
    };
    let incomplete_stroke_count = startup_state.incomplete_stroke_count();
    let historical_interrupted_strokes_at_start = startup_state.stroke_interruptions.len();
    let session_path = if read_only_project.is_some() {
        None
    } else {
        options.session_path.clone()
    };
    let (session_writer, session_writer_failed, diagnostics_status, diagnostics_stage) =
        if read_only_project.is_some() {
            (None, true, None, None)
        } else {
            match session_path.as_ref() {
                Some(path) => match SessionWriter::create(path.clone(), &metadata) {
                    Ok(writer) => (Some(writer), false, None, None),
                    Err(error) => (
                        None,
                        true,
                        Some(format!(
                            "diagnostic TSV creation failed at {:?}; canonical project capture continues",
                            error.stage
                        )),
                        Some(error.stage),
                    ),
                },
                None => (
                    None,
                    true,
                    Some(
                        "Windows LocalAppData was unavailable for diagnostic TSV; canonical project capture continues"
                            .to_owned(),
                    ),
                    Some(SessionOutputStage::CreateDirectory),
                ),
            }
        };
    let project_writer = project.take().map(ProjectWriterHandle::spawn).transpose()?;
    let project_is_read_only = read_only_project.is_some();
    let readonly_status_text = read_only_project.as_ref().map(read_only_project_status);
    let ui_capture_mode = if project_is_read_only {
        CaptureMode::DirectWmPointer
    } else {
        capture_mode
    };
    let controlled_stall_ms = if project_is_read_only {
        None
    } else {
        options.controlled_stall_ms
    };
    let initial_canvas_status = if let Some(readonly_status) = readonly_status_text.as_deref() {
        format!(
            "{readonly_status} | {incomplete_stroke_count} unfinished/in-progress stroke(s) remain raw; no pen-up or commit was synthesized"
        )
    } else {
        startup_canvas_status(project_recovery_note.as_deref(), incomplete_stroke_count)
    };
    let probe_state = Rc::new(RefCell::new(ProbeState::default()));
    probe_state.borrow_mut().set_capture_mode(ui_capture_mode);
    if let Some(stage) = diagnostics_stage {
        probe_state
            .borrow_mut()
            .record_session_output_failure(stage);
        eprintln!(
            "DIAGNOSTICS INCOMPLETE: {}",
            diagnostics_status
                .as_deref()
                .unwrap_or("diagnostic TSV unavailable")
        );
    }
    let wintab_capture = {
        let mut state = probe_state.borrow_mut();
        WintabCapture::new(ui_capture_mode, app_clock_origin, &mut state)
    };
    let wintab = Rc::new(RefCell::new(wintab_capture));
    let wintab_control_pending = Arc::new(AtomicBool::new(false));
    let mut builder = EventLoop::builder();
    #[cfg(test)]
    {
        use winit::platform::windows::EventLoopBuilderExtWindows;
        builder.with_any_thread(true);
    }
    win32_pointer::install_message_hook(
        &mut builder,
        Rc::clone(&probe_state),
        ui_capture_mode,
        Rc::clone(&wintab),
        app_clock_origin,
        Arc::clone(&wintab_control_pending),
    );
    let event_loop = builder.build()?;
    let mut app = ProbeApp {
        window: None,
        focused: None,
        client_size: None,
        last_title: None,
        last_title_update: None,
        startup_error: None,
        capture_mode: ui_capture_mode,
        app_clock_origin,
        probe_state: Rc::clone(&probe_state),
        wintab: Rc::clone(&wintab),
        wintab_control_observer: None,
        wintab_control_pending,
        session_writer,
        session_path,
        session_writer_failed,
        diagnostics_status,
        project_writer,
        read_only_project,
        project_path: project_path.clone(),
        project_journal_id,
        local_convert_provider,
        provider_worker: None,
        pending_convert: None,
        #[cfg(test)]
        last_provider_error_code: None,
        #[cfg(test)]
        injected_modal_observer_poison: false,
        #[cfg(test)]
        poisoned_close_choice_override: None,
        #[cfg(test)]
        project_capacity_close_choice_override: None,
        #[cfg(test)]
        project_window_launch_override: None,
        #[cfg(test)]
        read_only_gui_observed: options.read_only_gui_observed,
        correction_session: initial_correction_session,
        pending_correction: None,
        pending_export: None,
        export_formats: export::ExportFormats::DEFAULT,
        next_correction_id: 1,
        correction_focus: CorrectionPaneFocus::None,
        correction_panel_status: initial_correction_status,
        provider_config_path_editor: CorrectionTextEditor::new(&provider_config_path_text)?,
        provider_id_editor: CorrectionTextEditor::new(&provider_id_text)?,
        export_path_editor: CorrectionTextEditor::new("")?,
        direct_ui_pointer_owners: DirectUiPointerOwnerTracker::default(),
        deferred_pane_actions: Vec::new(),
        correction_pane_scroll: CorrectionPaneScrollOffsets::default(),
        pane_text_measurements: GdiTextAdvanceCache::default(),
        correction_editor_browse_mode: false,
        correction_mouse_selection_anchor: None,
        correction_mouse_selecting: false,
        alt_graph_active: false,
        next_convert_generation: 1,
        project_generation: 1,
        convert_view_generation: 0,
        active_session_id,
        active_config_id,
        direct_input_tracker: CanvasInputTracker::default(),
        canvas_tool_gesture_tracker: CanvasToolGestureTracker::default(),
        deferred_canvas_intents: Vec::new(),
        last_project_message_sequence: 0,
        pending_record_cursor: PendingRecordCursor::default(),
        next_project_batch_id: 1,
        deferred_capture_batch: None,
        unwritten_capture_batches: Vec::new(),
        project_capacity_recovery: None,
        project_incomplete_reason: None,
        project_recovery_note: project_recovery_note.clone(),
        historical_interrupted_strokes_at_start,
        controlled_stall: ControlledStallTrigger::new(controlled_stall_ms),
        canvas_scene,
        canvas_viewport: CanvasViewport::default(),
        canvas_origin: None,
        canvas_dpi_scale_factor: 1.0,
        canvas_cursor_client: None,
        canvas_modifiers: ModifiersState::empty(),
        canvas_selection_drag_start: None,
        canvas_move_drag_start: None,
        canvas_pan_drag_last: None,
        canvas_status: initial_canvas_status,
        close_state: CloseState::Open,
        close_after_correction_ack: false,
        project_finish_result: None,
        owned_dialog_open: false,
        modal_native_observer: None,
        pending_close_choice_resolution: None,
        poisoned_close_prompt_pending: false,
        poisoned_close_recovery_active: false,
        project_writer_stopped_with_deferred_batch: false,
        deferred_owned_modal_request: None,
    };
    let run_result = event_loop.run_app(&mut app);
    if let Err(error) = &run_result {
        let message = format!("Winit event loop failed: {error}");
        app.record_lifecycle_issue(LifecycleEventKind::EventLoopFailed, message.clone());
        app.startup_error.get_or_insert(message);
    }
    if ui_capture_mode == CaptureMode::Wintab {
        app.drain_wintab_control_notifications();
    }
    wintab.borrow_mut().close(&mut probe_state.borrow_mut());
    if ui_capture_mode == CaptureMode::Wintab {
        app.drain_wintab_control_notifications();
        if let Some(observer) = app.wintab_control_observer.as_mut() {
            let hwnd = observer.hwnd_raw();
            if let Err(win32_error) = observer.remove() {
                wintab.borrow_mut().report_control_observer_removal_failure(
                    hwnd,
                    win32_error,
                    &mut probe_state.borrow_mut(),
                );
                if let Err(retry_error) = observer.remove() {
                    wintab.borrow_mut().report_control_observer_removal_failure(
                        hwnd,
                        retry_error,
                        &mut probe_state.borrow_mut(),
                    );
                }
            }
        }
        app.drain_wintab_control_notifications();
    }
    if let Err(error) = app.finish_project_writer() {
        app.startup_error = Some(format!("project journal remains partial: {error}"));
    } else {
        if app.read_only_project.is_some() {
            println!("Read-only project view: {}", app.project_path.display());
        } else {
            println!("Local project journal: {}", app.project_path.display());
            if let Some(reason) = app.project_incomplete_reason.as_deref() {
                println!("Project finalization status: INCOMPLETE — {reason}");
            } else if app.historical_interrupted_strokes_at_start > 0 {
                println!(
                    "Project finalization status: clean close with no active stroke; {} previously interrupted stroke(s) remain as raw history and are not rendered complete",
                    app.historical_interrupted_strokes_at_start
                );
            }
            if let Some(note) = app.project_recovery_note.as_deref() {
                println!("Project recovery note: {note}");
            }
        }
    }
    let mut finalized_path = None;
    if !app.session_writer_failed && app.session_writer.is_some() {
        let mut output_ok = app.flush_pending_records() && !app.session_writer_failed;
        if output_ok {
            output_ok = app.write_runtime_metadata() && !app.session_writer_failed;
        }
        if output_ok {
            output_ok = app.flush_pending_records() && !app.session_writer_failed;
        }
        if output_ok && let Some(writer) = app.session_writer.take() {
            let process_cpu_end = process_cpu_snapshot(app.app_clock_origin);
            let process_cpu_measurement = measure_process_cpu(process_cpu_start, process_cpu_end);
            match writer.finish(
                probe_state.borrow().summary(),
                app.app_clock_origin.elapsed().as_nanos(),
                process_cpu_measurement,
            ) {
                Ok(path) => finalized_path = Some(path),
                Err(error) => {
                    let message = format!(
                        "diagnostic TSV finalization failed at {:?}; canonical project was saved",
                        error.stage
                    );
                    app.note_diagnostics_failure(error.stage, &message);
                }
            }
        }
    }

    if let Some(path) = finalized_path {
        println!("Local session file: {}", path.display());
        match read_report(&path) {
            Ok(mut report) => print!("{}", report.format_text()),
            Err(error) => {
                if app.diagnostics_status.is_none() {
                    let message = format!(
                        "diagnostic TSV report could not be parsed: {error}; canonical project was saved"
                    );
                    app.diagnostics_status = Some(message.clone());
                    eprintln!("DIAGNOSTICS INCOMPLETE: {message}");
                }
            }
        }
    } else if let Some(path) = app.session_path.as_deref()
        && app.diagnostics_status.is_none()
    {
        let message = format!("diagnostic TSV remains partial at {}", path.display());
        app.diagnostics_status = Some(message.clone());
        eprintln!("DIAGNOSTICS INCOMPLETE: {message}");
    }

    run_result?;
    if ui_capture_mode == CaptureMode::Wintab {
        let session = wintab.borrow();
        println!(
            "Wintab session ended: {:?}; latest issue {:?}",
            session.status(),
            session.latest_issue()
        );
    }

    if let Some(message) = app.startup_error {
        return Err(io::Error::other(message).into());
    }

    Ok(())
}

fn run() -> Result<(), Box<dyn Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if (arguments.len() == 3 || arguments.len() == 4) && arguments[0] == "--benchmark-batch" {
        return benchmark::run_batch_cli(
            Path::new(&arguments[1]),
            Path::new(&arguments[2]),
            arguments.get(3).map(Path::new),
        );
    }
    if arguments.len() == 1 && arguments[0] == "--help" {
        println!(
            "LassoInk M3 minimal canvas; Direct WM_POINTER with Windows Ink ON is the owner-tested capture lock"
        );
        println!("Usage: lassoink-capture-probe [options]");
        println!("  --capture-mode direct|wintab");
        println!(
            "  Supported tested capture setup: Direct WM_POINTER/GetPointerPenInfoHistory with Windows Ink ON"
        );
        println!(
            "  Ink OFF may suppress Direct PT_PEN; public mouse/Winit events remain diagnostic and never become ink"
        );
        println!("  Wintab is an explicit diagnostic mode, not a fallback for Direct capture");
        println!("  --session-dir PATH | --session-path PATH");
        println!("  --session-dir sets both default project and diagnostic directories");
        println!("  --project-path PATH | --open-project PATH");
        println!("Default projects: %LOCALAPPDATA%\\LassoInk\\Projects (Windows Known Folder)");
        println!(
            "Default diagnostics: %LOCALAPPDATA%\\LassoInk\\Diagnostics (Windows Known Folder)"
        );
        println!("  --provider-config PATH [--provider-id ID] (explicit local Convert provider)");
        println!("  --trial-id ID --windows-ink on|off|unknown");
        println!("  --tablet-profile default|osu|unknown");
        println!("  --driver-version TEXT --active-area TEXT --mapped-display TEXT");
        println!("  --pressure-curve TEXT --windows-build TEXT");
        println!("  --controlled-stall-ms 1..30000 (press F9 once while capture is running)");
        println!("  --report PATH --help --version --status");
        println!("  --benchmark-batch CASES.json PROVIDERS.json [CORPUS-ANNOTATIONS.json]");
        println!(
            "Benchmark artifacts are local-only; never include credentials or private corpus data in Git."
        );
        println!("{STATUS}");
        println!("{CONVERT_POLICY}");
        println!("{STORAGE_POLICY}");
        return Ok(());
    }
    if arguments.len() == 1 && arguments[0] == "--version" {
        println!(
            "lassoink-capture-probe {} (M3 minimal canvas; source {} dirty {}; build {} profile {} target {} rustc {})",
            env!("CARGO_PKG_VERSION"),
            env!("LASSOINK_BUILD_GIT_SHA"),
            env!("LASSOINK_BUILD_TREE_DIRTY"),
            env!("LASSOINK_BUILD_ID"),
            env!("LASSOINK_BUILD_PROFILE"),
            env!("LASSOINK_BUILD_TARGET"),
            env!("LASSOINK_BUILD_RUSTC")
        );
        return Ok(());
    }
    if arguments.len() == 1 && arguments[0] == "--status" {
        println!("{STATUS}");
        println!("{CONVERT_POLICY}");
        println!("{STORAGE_POLICY}");
        match user_data::app_directories() {
            Ok(directories) => {
                println!(
                    "Default project directory: {}",
                    directories.projects.display()
                );
                println!(
                    "Default diagnostics directory: {}",
                    directories.diagnostics.display()
                );
            }
            Err(_) => println!(
                "Default project/diagnostics directories: Windows LocalAppData unavailable"
            ),
        }
        println!(
            "Gate 0 hardware status: PROVISIONAL PASS for the owner-tested Direct WM_POINTER + Windows Ink ON setup; criterion-8 CPU/physical latency debt is partial and nonblocking."
        );
        println!("This software session is not hardware qualification or a Gate 1 selection.");
        return Ok(());
    }
    if arguments.len() == 2 && arguments[0] == "--report" {
        let mut report = read_report(Path::new(&arguments[1]))?;
        print!("{}", report.format_text());
        return Ok(());
    }
    run_window(parse_run_options(&arguments)?)
}

fn parse_run_options(arguments: &[String]) -> Result<RunOptions, io::Error> {
    let mut capture_mode = CaptureMode::DirectWmPointer;
    let mut session_directory = None;
    let mut explicit_session_path = None;
    let mut explicit_project_path = None;
    let mut open_project = false;
    let mut metadata = BTreeMap::new();
    let mut controlled_stall_ms = None;
    let mut provider_config_path = None;
    let mut provider_selection_id = None;
    let mut index = 0usize;
    while index < arguments.len() {
        let flag = arguments[index].as_str();
        index += 1;
        let value = |index: &mut usize| -> Result<String, io::Error> {
            let Some(value) = arguments.get(*index) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{flag} requires a value"),
                ));
            };
            *index += 1;
            Ok(value.clone())
        };
        match flag {
            "--capture-mode" => {
                capture_mode = match value(&mut index)?.as_str() {
                    "direct" => CaptureMode::DirectWmPointer,
                    "wintab" => CaptureMode::Wintab,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--capture-mode must be direct or wintab",
                        ));
                    }
                };
            }
            "--session-dir" => session_directory = Some(PathBuf::from(value(&mut index)?)),
            "--session-path" => explicit_session_path = Some(PathBuf::from(value(&mut index)?)),
            "--project-path" => {
                explicit_project_path = Some(PathBuf::from(value(&mut index)?));
                open_project = false;
            }
            "--open-project" => {
                explicit_project_path = Some(PathBuf::from(value(&mut index)?));
                open_project = true;
            }
            "--provider-config" => {
                provider_config_path = Some(PathBuf::from(value(&mut index)?));
            }
            "--provider-id" => {
                provider_selection_id = Some(value(&mut index)?);
            }
            "--trial-id" => {
                metadata.insert("trial_id".to_owned(), value(&mut index)?);
            }
            "--windows-ink" => {
                let setting = value(&mut index)?;
                if !matches!(setting.as_str(), "on" | "off" | "unknown") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--windows-ink must be on, off, or unknown",
                    ));
                }
                metadata.insert("windows_ink_state_declared".to_owned(), setting);
            }
            "--tablet-profile" => {
                let profile = value(&mut index)?;
                if !matches!(profile.as_str(), "default" | "osu" | "unknown") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--tablet-profile must be default, osu, or unknown",
                    ));
                }
                metadata.insert("tablet_profile_declared".to_owned(), profile);
            }
            "--driver-version" => {
                metadata.insert(
                    "tablet_driver_version_declared".to_owned(),
                    value(&mut index)?,
                );
            }
            "--active-area" => {
                metadata.insert("active_area_declared".to_owned(), value(&mut index)?);
            }
            "--mapped-display" => {
                metadata.insert("mapped_display_declared".to_owned(), value(&mut index)?);
            }
            "--pressure-curve" => {
                metadata.insert("pressure_curve_declared".to_owned(), value(&mut index)?);
            }
            "--windows-build" => {
                metadata.insert("windows_build_reported".to_owned(), value(&mut index)?);
                metadata.insert(
                    "windows_build_source".to_owned(),
                    "runner registry or explicit CLI input".to_owned(),
                );
            }
            "--controlled-stall-ms" => {
                let stall = value(&mut index)?.parse::<u64>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid stall duration")
                })?;
                if !(1..=30_000).contains(&stall) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "controlled stall must be between 1 and 30000 ms",
                    ));
                }
                controlled_stall_ms = Some(stall);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown argument {flag:?}; run with --help"),
                ));
            }
        }
    }

    if provider_selection_id.is_some() && provider_config_path.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--provider-id requires --provider-config",
        ));
    }

    let needs_local_app_data = (explicit_project_path.is_none() && session_directory.is_none())
        || (explicit_session_path.is_none() && session_directory.is_none());
    let app_directories = needs_local_app_data.then(user_data::app_directories);
    let project_path = if let Some(path) = explicit_project_path {
        path
    } else if let Some(directory) = session_directory.as_deref() {
        default_project_path(directory)
    } else {
        match app_directories.as_ref() {
            Some(Ok(directories)) => default_project_path(&directories.projects),
            Some(Err(error)) => return Err(io::Error::new(error.kind(), error.to_string())),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Windows LocalAppData could not be resolved for the default project directory",
                ));
            }
        }
    };
    let session_path = explicit_session_path.or_else(|| {
        session_directory
            .as_deref()
            .map(default_session_path)
            .or_else(|| {
                app_directories
                    .as_ref()
                    .and_then(|directories| directories.as_ref().ok())
                    .map(|directories| default_session_path(&directories.diagnostics))
            })
    });
    Ok(RunOptions {
        capture_mode,
        session_path,
        project_path,
        open_project,
        metadata,
        controlled_stall_ms,
        provider_config_path,
        provider_selection_id,
        #[cfg(test)]
        read_only_gui_observed: None,
    })
}

fn default_project_path(directory: &Path) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    directory.join(format!("project-{timestamp}-{}.inkj", process::id()))
}

fn schema_four_project_path(source: &Path) -> PathBuf {
    let stem = source
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("project");
    source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}.schema4.inkj"))
}

#[cfg(test)]
mod project_path_option_tests {
    use super::{parse_run_options, user_data};
    use std::path::Path;

    #[test]
    fn default_project_and_diagnostics_roots_use_separate_local_appdata_directories() {
        let directories = user_data::app_directories().unwrap();
        let options = parse_run_options(&[]).unwrap();

        assert_eq!(
            options.project_path.parent(),
            Some(directories.projects.as_path())
        );
        assert_eq!(
            options.session_path.as_deref().and_then(Path::parent),
            Some(directories.diagnostics.as_path())
        );
        assert_ne!(
            options.project_path.parent(),
            options.session_path.as_deref().and_then(Path::parent)
        );
    }

    #[test]
    fn explicit_session_directory_keeps_legacy_shared_default_paths() {
        let directory = std::env::temp_dir().join("lassoink-explicit-session-dir");
        let options = parse_run_options(&[
            "--session-dir".to_owned(),
            directory.to_string_lossy().into_owned(),
        ])
        .unwrap();

        assert_eq!(options.project_path.parent(), Some(directory.as_path()));
        assert_eq!(
            options.session_path.as_deref().and_then(Path::parent),
            Some(directory.as_path())
        );
    }

    #[test]
    fn explicit_project_and_diagnostic_paths_keep_their_cli_meaning() {
        let project = std::env::temp_dir().join("selected-project.inkj");
        let diagnostics = std::env::temp_dir().join("selected-session.tsv");
        let options = parse_run_options(&[
            "--open-project".to_owned(),
            project.to_string_lossy().into_owned(),
            "--session-path".to_owned(),
            diagnostics.to_string_lossy().into_owned(),
        ])
        .unwrap();

        assert!(options.open_project);
        assert_eq!(options.project_path, project);
        assert_eq!(options.session_path, Some(diagnostics));
    }

    #[test]
    fn explicit_single_output_paths_do_not_redirect_the_other_default() {
        let directories = user_data::app_directories().unwrap();
        let project = std::env::temp_dir().join("explicit-project-only.inkj");
        let project_options = parse_run_options(&[
            "--project-path".to_owned(),
            project.to_string_lossy().into_owned(),
        ])
        .unwrap();
        assert_eq!(project_options.project_path, project);
        assert_eq!(
            project_options
                .session_path
                .as_deref()
                .and_then(Path::parent),
            Some(directories.diagnostics.as_path())
        );

        let diagnostics = std::env::temp_dir().join("explicit-diagnostics-only.tsv");
        let diagnostics_options = parse_run_options(&[
            "--session-path".to_owned(),
            diagnostics.to_string_lossy().into_owned(),
        ])
        .unwrap();
        assert_eq!(diagnostics_options.session_path, Some(diagnostics));
        assert_eq!(
            diagnostics_options.project_path.parent(),
            Some(directories.projects.as_path())
        );
    }
}

#[cfg(test)]
mod close_workflow_tests {
    use super::{
        CloseChoiceResolution, ClosePromptMode, CloseRequestPlan, close_prompt_mode,
        close_request_plan, poisoned_close_prompt_ready, resolve_close_choice,
        resolve_poisoned_close_choice,
    };
    use crate::project_dialog::CloseChoice;

    #[test]
    fn close_waits_for_canonical_batches_and_correction_ack_before_prompting() {
        assert_eq!(
            close_request_plan(true, true, true, true),
            CloseRequestPlan::WaitForCapturedBatch
        );
        assert_eq!(
            close_request_plan(false, true, true, false),
            CloseRequestPlan::WaitForCorrectionWrite
        );
        assert_eq!(
            close_request_plan(false, false, true, false),
            CloseRequestPlan::AskForChoice
        );
        assert_eq!(
            close_request_plan(false, false, false, false),
            CloseRequestPlan::BeginShutdown
        );
    }

    #[test]
    fn close_save_never_commits_ime_implicitly_and_discard_is_explicit() {
        assert_eq!(
            resolve_close_choice(CloseChoice::Save, true, true),
            CloseChoiceResolution::RequireImeResolution
        );
        assert_eq!(
            resolve_close_choice(CloseChoice::Save, true, false),
            CloseChoiceResolution::Save
        );
        assert_eq!(
            resolve_close_choice(CloseChoice::Discard, true, true),
            CloseChoiceResolution::Discard
        );
        assert_eq!(
            resolve_close_choice(CloseChoice::Cancel, true, true),
            CloseChoiceResolution::Cancel
        );
        assert_eq!(
            resolve_close_choice(CloseChoice::Save, false, false),
            CloseChoiceResolution::BeginShutdown
        );
    }

    #[test]
    fn injected_poison_reaches_recovery_and_keeps_choice_semantics() {
        let observer_poisoned = true;
        assert_eq!(
            close_prompt_mode(observer_poisoned),
            ClosePromptMode::PoisonedCloseRecovery
        );
        assert_eq!(close_prompt_mode(false), ClosePromptMode::GuardedOwnedModal);

        let mut queued_raw_batch = Some(vec!["fixed synthetic raw event"]);
        let raw_before = queued_raw_batch.clone();
        assert!(!poisoned_close_prompt_ready(
            observer_poisoned,
            false,
            queued_raw_batch.is_some(),
            false,
        ));
        assert!(!poisoned_close_prompt_ready(
            observer_poisoned,
            false,
            false,
            true
        ));
        assert_eq!(queued_raw_batch, raw_before);
        queued_raw_batch = None;
        assert!(poisoned_close_prompt_ready(
            observer_poisoned,
            false,
            queued_raw_batch.is_some(),
            false,
        ));

        assert_eq!(
            resolve_poisoned_close_choice(CloseChoice::Save, true, false),
            CloseChoiceResolution::Save
        );
        assert_eq!(
            resolve_poisoned_close_choice(CloseChoice::Discard, true, false),
            CloseChoiceResolution::Discard
        );
        assert_eq!(
            resolve_poisoned_close_choice(CloseChoice::Cancel, true, false),
            CloseChoiceResolution::Cancel
        );
        assert_eq!(queued_raw_batch, None);
    }
}

fn legacy_migration_recovery_note(
    source_path: &Path,
    destination_path: &Path,
    source_schema_version: u32,
) -> String {
    format!(
        "legacy schema {source_schema_version} source {} ended in a torn final record; only its validated prefix was migrated to {}; selected source file remains unchanged",
        source_path.display(),
        destination_path.display()
    )
}

fn active_project_recovery_note(project_path: &Path) -> String {
    format!(
        "active schema-4 project {} ended in a torn final record; only the validated prefix was retained and the torn tail was truncated before append",
        project_path.display()
    )
}

fn startup_metadata_rows(
    metadata: &BTreeMap<String, String>,
    session_id: &str,
) -> Vec<JournalMetadata> {
    metadata
        .iter()
        .map(|(key, value)| JournalMetadata {
            scope: MetadataScope::Session,
            scope_id: session_id.to_owned(),
            source_api: None,
            device_id: None,
            key: key.clone(),
            value: value.clone(),
            provenance: if key == "project_recovery_note" {
                "project parser/append recovery observation".to_owned()
            } else {
                "owner declaration or runtime build fact".to_owned()
            },
            app_arrival_elapsed_ns: 0,
        })
        .collect()
}

fn startup_canvas_origin_metadata(
    session_id: &str,
    origin: CanvasOrigin,
    app_arrival_elapsed_ns: u128,
) -> [JournalMetadata; 2] {
    [
        JournalMetadata {
            scope: MetadataScope::Session,
            scope_id: session_id.to_owned(),
            source_api: None,
            device_id: None,
            key: "canvas-origin-x-screen-px".to_owned(),
            value: origin.x_screen_px.to_string(),
            provenance: "Winit client origin mapped to screen pixels at session start".to_owned(),
            app_arrival_elapsed_ns,
        },
        JournalMetadata {
            scope: MetadataScope::Session,
            scope_id: session_id.to_owned(),
            source_api: None,
            device_id: None,
            key: "canvas-origin-y-screen-px".to_owned(),
            value: origin.y_screen_px.to_string(),
            provenance: "Winit client origin mapped to screen pixels at session start".to_owned(),
            app_arrival_elapsed_ns,
        },
    ]
}

fn startup_canvas_origin_reservations(session_id: &str) -> Vec<JournalMetadata> {
    Vec::from(startup_canvas_origin_metadata(
        session_id,
        CanvasOrigin {
            x_screen_px: i64::MIN,
            y_screen_px: i64::MIN,
        },
        u128::MAX,
    ))
}

fn read_only_project_status(project: &journal::ReadOnlyProject) -> String {
    let reason = match project.reason {
        journal::ReadOnlyProjectReason::ReadOnlyLease => {
            "opened under a stable read-only project lease; no new session or capture was written"
                .to_owned()
        }
        journal::ReadOnlyProjectReason::StorageCapacity(limit) => format!(
            "startup metadata would exceed the {limit:?} journal capacity; no startup rows were written"
        ),
        journal::ReadOnlyProjectReason::LegacyMigrationCapacity(limit) => format!(
            "legacy migration and startup metadata would exceed the {limit:?} journal capacity; the selected source was not changed"
        ),
        journal::ReadOnlyProjectReason::StartupWriteFailure => {
            "startup file operations failed after preflight; the parser-verified prefix remains read-only, and startup metadata or tail recovery may be incomplete".to_owned()
        }
    };
    let recovery = if project.recovery.truncated_final_record {
        " A torn final row remains untouched; only its validated prefix is shown."
    } else {
        ""
    };
    let snapshot = match &project.snapshot_disposition {
        journal::SnapshotDisposition::Used => format!(
            " Snapshot plus {} tail record(s) matched full replay.",
            project.snapshot_tail_records
        ),
        journal::SnapshotDisposition::Missing => {
            " No snapshot was present; canonical replay was used.".to_owned()
        }
        journal::SnapshotDisposition::Rejected(_) => {
            " The snapshot was rejected; canonical replay was used.".to_owned()
        }
    };
    format!("READ ONLY: {reason}.{recovery}{snapshot}")
}

fn project_recovery_status(note: &str) -> String {
    let legacy_source = note.contains("legacy schema");
    let active_project = note.contains("active schema-4 project");
    let summary = match (legacy_source, active_project) {
        (true, true) => {
            "PROJECT RECOVERY: truncated tails omitted; validated prefixes retained; legacy source unchanged."
        }
        (true, false) => {
            "PROJECT RECOVERY: only validated legacy prefix migrated; selected source unchanged."
        }
        (false, true) => {
            "PROJECT RECOVERY: only validated active-project prefix retained; torn tail removed."
        }
        (false, false) => "PROJECT RECOVERY: validated prefix used; see project metadata.",
    };
    format!("{summary} Details are recorded in project metadata.")
}

fn startup_canvas_status(recovery_note: Option<&str>, incomplete_strokes: usize) -> String {
    match (recovery_note, incomplete_strokes) {
        (Some(note), count) if count > 0 => format!(
            "{} | {count} interrupted/in-progress stroke(s) remain raw; lift before restarting",
            project_recovery_status(note)
        ),
        (Some(note), _) => project_recovery_status(note),
        (None, count) if count > 0 => format!(
            "{count} interrupted/in-progress stroke(s) remain as raw history and are not rendered complete; lift before restarting"
        ),
        (None, _) => {
            "F1 pen | F2 eraser | F3 select | F4 Convert (explicit local provider)".to_owned()
        }
    }
}

fn capture_mode_label(mode: CaptureMode) -> &'static str {
    match mode {
        CaptureMode::DirectWmPointer => "direct-wm-pointer",
        CaptureMode::Wintab => "wintab",
    }
}

fn opt_text<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

fn debug_opt_text<T: std::fmt::Debug>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| format!("{value:?}"))
}

fn main() {
    if let Err(error) = run() {
        let message = format!("lassoink-capture-probe: {error}");
        eprintln!("{message}");
        project_dialog::show_startup_error(&message);
        process::exit(1);
    }
}

#[cfg(test)]
mod status_tests {
    use super::{capture_state, latest_startup_issue_label, timing_state};
    use crate::win32_pointer::{
        CaptureIssue, CaptureMode, NativeApi, ProbeSummary, StorageLimit, WintabPacketTimeMode,
        WintabStatus,
    };

    #[test]
    fn missing_pointer_apis_are_reported_as_capture_unavailable() {
        let summary = ProbeSummary {
            pointer_api_available: false,
            pointer_api_issue: Some(CaptureIssue::ApiUnavailable {
                api: NativeApi::GetPointerType,
                win32_error: 126,
            }),
            ..ProbeSummary::default()
        };

        assert!(capture_state(summary).starts_with("CAPTURE UNAVAILABLE:"));
        assert!(capture_state(summary).contains("GetPointerType"));
    }

    #[test]
    fn missing_qpc_frequency_is_a_timing_warning_without_blocking_capture() {
        let summary = ProbeSummary {
            pointer_api_available: true,
            qpc_frequency_issue: Some(CaptureIssue::QpcFrequencyUnavailable { win32_error: 5 }),
            latest_startup_issue: Some(CaptureIssue::QpcFrequencyUnavailable { win32_error: 5 }),
            ..ProbeSummary::default()
        };

        assert_eq!(capture_state(summary), "in-memory capture active");
        assert!(timing_state(summary).starts_with("TIMING WARNING:"));
        assert!(timing_state(summary).contains("QpcFrequencyUnavailable"));
        assert!(latest_startup_issue_label(summary).contains("QpcFrequencyUnavailable"));
    }

    #[test]
    fn unavailable_wintab_mode_does_not_report_direct_capture_as_fallback() {
        let summary = ProbeSummary {
            capture_mode: CaptureMode::Wintab,
            pointer_api_available: true,
            wintab_status: WintabStatus::Unavailable,
            ..ProbeSummary::default()
        };

        assert!(capture_state(summary).starts_with("CAPTURE UNAVAILABLE: Wintab"));
    }

    #[test]
    fn wintab_time_status_reports_configured_raw_domain() {
        let summary = ProbeSummary {
            capture_mode: CaptureMode::Wintab,
            wintab_status: WintabStatus::Available,
            wintab_packet_time_mode: Some(WintabPacketTimeMode::RelativeMilliseconds),
            ..ProbeSummary::default()
        };

        assert!(timing_state(summary).contains("raw relative milliseconds"));
        assert!(timing_state(summary).contains("app clock separate"));
    }

    #[test]
    fn project_incomplete_status_does_not_mislabel_non_backpressure_as_backpressure() {
        let incomplete = ProbeSummary {
            storage_limit: Some(StorageLimit::ProjectIncomplete),
            ..ProbeSummary::default()
        };
        assert_eq!(
            capture_state(incomplete),
            "CAPTURE INCOMPLETE: project or canvas failure"
        );
        let backpressure = ProbeSummary {
            storage_limit: Some(StorageLimit::ProjectWriter),
            ..ProbeSummary::default()
        };
        assert_eq!(
            capture_state(backpressure),
            "CAPTURE INCOMPLETE: project writer backpressure"
        );
    }
}

#[cfg(test)]
mod project_recovery_note_tests {
    use super::{
        active_project_recovery_note, legacy_migration_recovery_note, startup_canvas_status,
    };
    use std::path::Path;

    #[test]
    fn legacy_truncated_migration_note_names_validated_prefix_and_unchanged_source() {
        let note = legacy_migration_recovery_note(
            Path::new("selected-legacy.inkj"),
            Path::new("selected-legacy.schema4.inkj"),
            2,
        );
        assert!(note.contains("schema 2"));
        assert!(note.contains("only its validated prefix was migrated"));
        assert!(note.contains("selected source file remains unchanged"));
        assert!(note.contains("selected-legacy.inkj"));
        assert!(note.contains("selected-legacy.schema4.inkj"));
        let status = super::project_recovery_status(&note);
        assert!(status.contains("validated legacy prefix migrated"));
        assert!(status.contains("source unchanged"));
        let combined = startup_canvas_status(Some(&note), 2);
        assert!(combined.contains("validated legacy prefix migrated"));
        assert!(combined.contains("2 interrupted/in-progress stroke(s) remain raw"));
    }

    #[test]
    fn torn_schema_four_append_note_names_recovered_prefix_and_truncated_tail() {
        let note = active_project_recovery_note(Path::new("active-project.inkj"));
        assert!(note.contains("schema-4"));
        assert!(note.contains("only the validated prefix was retained"));
        assert!(note.contains("torn tail was truncated before append"));
        assert!(note.contains("active-project.inkj"));
        let status = super::project_recovery_status(&note);
        assert!(status.contains("validated active-project prefix retained"));
        assert!(status.contains("torn tail removed"));
    }
}

#[cfg(test)]
mod controlled_stall_tests {
    use super::ControlledStallTrigger;
    use winit::{
        event::ElementState,
        keyboard::{KeyCode, PhysicalKey},
    };

    #[test]
    fn startup_wait_does_not_arm_stall_and_operator_f9_triggers_once() {
        let mut trigger = ControlledStallTrigger::new(Some(2_000));

        // Startup/about-to-wait has no automatic path to arm or consume a stall.
        assert_eq!(trigger.take_armed_once(), None);
        assert!(!trigger.observe_operator_key(
            &PhysicalKey::Code(KeyCode::F8),
            ElementState::Pressed,
            false,
        ));
        assert!(!trigger.observe_operator_key(
            &PhysicalKey::Code(KeyCode::F9),
            ElementState::Pressed,
            true,
        ));
        assert_eq!(trigger.take_armed_once(), None);

        assert!(trigger.observe_operator_key(
            &PhysicalKey::Code(KeyCode::F9),
            ElementState::Pressed,
            false,
        ));
        assert_eq!(trigger.take_armed_once(), Some(2_000));
        assert_eq!(trigger.take_armed_once(), None);
        assert!(!trigger.observe_operator_key(
            &PhysicalKey::Code(KeyCode::F9),
            ElementState::Pressed,
            false,
        ));
    }
}

#[cfg(test)]
mod pending_record_cursor_tests {
    use super::{
        CaptureSource, DirectUiPointerOwnerTracker, DirectUiPointerRoute, LifecycleEventKind,
        LifecycleEventRecord, PendingRecordCursor, PointerMessageKind, ProbeRecord, ProbeState,
        close_resolution_transition_ready, modal_canonical_capture_permitted,
        modal_capture_fence_ready, modal_probe_fence_is_owned, modal_window_event_is_observable,
        with_owned_modal_flag,
    };
    use crate::win32_pointer::MAX_RETAINED_RECORDS;
    use winit::event::WindowEvent;

    fn pending_pre_scope_row(sequence: u128) -> ProbeRecord {
        ProbeRecord::Lifecycle(LifecycleEventRecord {
            source: CaptureSource::ApplicationLifecycle,
            kind: LifecycleEventKind::WindowFocusGained,
            app_observed_elapsed_ns: sequence,
            message_id_raw: None,
            message_hwnd_raw_session_scoped: None,
            wparam_raw: None,
            lparam_raw: None,
            native_message_time_ms_raw: None,
            pointer_id_raw: None,
            winit_device_id_debug: None,
            event_loop_wait_start_elapsed_ns: None,
            event_loop_requested_resume_elapsed_ns: None,
            event_loop_wake_lateness_ns: None,
            controlled_stall_duration_ns: None,
            issue_debug: None,
        })
    }

    #[test]
    fn repeated_pending_buffer_scan_does_not_replay_lifecycle_after_new_start() {
        let mut cursor = PendingRecordCursor::default();
        let pending_records = ["leave", "new-down"];
        let mut active = false;
        for index in cursor.take_new_range(pending_records.len()) {
            match pending_records[index] {
                "leave" => active = false,
                "new-down" => active = true,
                _ => unreachable!(),
            }
        }
        assert!(active);
        assert!(cursor.take_new_range(pending_records.len()).is_empty());
        assert!(active, "the old leave must not interrupt the later start");
        cursor.reset_after_buffer_clear();
        assert_eq!(cursor.take_new_range(1), 0..1);
    }

    #[test]
    fn modal_scope_tags_only_its_rows_and_preserves_the_pre_scope_tail() {
        let mut state = ProbeState::default();
        state.record(ProbeRecord::Lifecycle(LifecycleEventRecord {
            source: CaptureSource::ApplicationLifecycle,
            kind: LifecycleEventKind::WindowFocusGained,
            app_observed_elapsed_ns: 1,
            message_id_raw: None,
            message_hwnd_raw_session_scoped: None,
            wparam_raw: None,
            lparam_raw: None,
            native_message_time_ms_raw: None,
            pointer_id_raw: None,
            winit_device_id_debug: None,
            event_loop_wait_start_elapsed_ns: None,
            event_loop_requested_resume_elapsed_ns: None,
            event_loop_wake_lateness_ns: None,
            controlled_stall_duration_ns: None,
            issue_debug: None,
        }));
        let mut cursor = PendingRecordCursor::default();
        assert_eq!(cursor.take_new_range(1), 0..1);
        state.begin_modal_observation().unwrap();
        state.record(ProbeRecord::Lifecycle(LifecycleEventRecord {
            source: CaptureSource::ApplicationLifecycle,
            kind: LifecycleEventKind::WindowFocusLost,
            app_observed_elapsed_ns: 2,
            message_id_raw: None,
            message_hwnd_raw_session_scoped: None,
            wparam_raw: None,
            lparam_raw: None,
            native_message_time_ms_raw: None,
            pointer_id_raw: None,
            winit_device_id_debug: None,
            event_loop_wait_start_elapsed_ns: None,
            event_loop_requested_resume_elapsed_ns: None,
            event_loop_wake_lateness_ns: None,
            controlled_stall_duration_ns: None,
            issue_debug: None,
        }));
        let fence = state.end_modal_observation().unwrap();

        assert!(modal_probe_fence_is_owned(&state, &fence));
        assert!(!state.pending_record_is_modal_owned(0));
        assert!(state.pending_record_is_modal_owned(1));
        assert_eq!(state.pending_records().len(), 2);
        assert_eq!(cursor.take_new_range(2), 1..2);
    }

    #[test]
    fn modal_open_refuses_full_and_deferred_pre_scope_rows_without_losing_them() {
        let mut state = ProbeState::default();
        for sequence in 0..MAX_RETAINED_RECORDS as u128 {
            state.record(pending_pre_scope_row(sequence));
        }
        // Keep the bounded pending-record store saturated with legitimate
        // pre-scope rows while the cursor and writer drain are still pending.
        assert_eq!(state.pending_records().len(), MAX_RETAINED_RECORDS);
        assert!(state.can_capture());

        let retained_rows = state.pending_records().to_vec();
        let retained_sequences = state.pending_record_observation_sequences().to_vec();
        let retained_count = state.pending_records().len();
        let mut cursor = PendingRecordCursor::default();
        let pending_len = state.pending_records().len();
        let ownership_len = state.pending_record_modal_ownership().len();
        assert!(!modal_capture_fence_ready(
            &cursor,
            pending_len,
            pending_len,
            ownership_len,
            false,
        ));
        assert_eq!(state.pending_records().len(), retained_count);
        assert_eq!(state.pending_records(), retained_rows.as_slice());
        assert_eq!(
            state.pending_record_observation_sequences(),
            retained_sequences.as_slice()
        );

        // A retained deferred batch continues to block opening after the
        // pending cursor has visited all rows, without clearing or replacing
        // those rows.
        assert!(!modal_capture_fence_ready(
            &cursor,
            pending_len,
            pending_len,
            ownership_len,
            true,
        ));
        let pending_range = cursor.take_new_range(pending_len);
        assert_eq!(pending_range, 0..pending_len);
        assert!(!modal_capture_fence_ready(
            &cursor,
            pending_len,
            pending_len,
            ownership_len,
            true,
        ));
        assert_eq!(state.pending_records().len(), retained_count);
        assert_eq!(state.pending_records(), retained_rows.as_slice());
        assert_eq!(
            state.pending_record_observation_sequences(),
            retained_sequences.as_slice()
        );
        assert!(modal_capture_fence_ready(
            &cursor,
            pending_len,
            pending_len,
            ownership_len,
            false,
        ));
    }

    #[test]
    fn confirmed_close_waits_for_owner_stroke_up_and_queued_tail() {
        let mut state = ProbeState::default();
        let mut cursor = PendingRecordCursor::default();
        let mut owners = DirectUiPointerOwnerTracker::default();
        let owner_key = (0xCAFE, 71);

        for (sequence, kind) in [
            (40, PointerMessageKind::Down),
            (41, PointerMessageKind::Update),
            (42, PointerMessageKind::Up),
        ] {
            state.record(pending_pre_scope_row(sequence));
            let pending_len = state.pending_records().len();
            if kind == PointerMessageKind::Down {
                assert!(!close_resolution_transition_ready(
                    &cursor,
                    pending_len,
                    state.pending_record_observation_sequences().len(),
                    state.pending_record_modal_ownership().len(),
                    false,
                    owners.has_active_contact(),
                ));
            }

            let new_rows = cursor.take_new_range(pending_len);
            assert_eq!(new_rows.len(), 1);
            let route = match kind {
                PointerMessageKind::Down => owners.route_down(owner_key, false, None),
                PointerMessageKind::Update | PointerMessageKind::Up => {
                    owners.route_continuation(owner_key, kind, None).0
                }
            };
            assert_eq!(route, DirectUiPointerRoute::Canvas);
            if kind == PointerMessageKind::Down {
                assert!(!close_resolution_transition_ready(
                    &cursor,
                    pending_len,
                    state.pending_record_observation_sequences().len(),
                    state.pending_record_modal_ownership().len(),
                    false,
                    owners.has_active_contact(),
                ));
            }
            let close_ready = close_resolution_transition_ready(
                &cursor,
                pending_len,
                state.pending_record_observation_sequences().len(),
                state.pending_record_modal_ownership().len(),
                false,
                owners.has_active_contact(),
            );
            assert_eq!(
                close_ready,
                kind == PointerMessageKind::Up,
                "a confirmed close must wait for the real Up in source order"
            );
        }

        let pending_len = state.pending_records().len();
        assert!(!close_resolution_transition_ready(
            &cursor,
            pending_len,
            state.pending_record_observation_sequences().len(),
            state.pending_record_modal_ownership().len(),
            true,
            false,
        ));
        assert!(close_resolution_transition_ready(
            &cursor,
            pending_len,
            state.pending_record_observation_sequences().len(),
            state.pending_record_modal_ownership().len(),
            false,
            false,
        ));
    }

    #[test]
    fn picker_error_and_close_modal_returns_restore_the_interaction_guard() {
        let mut dialog_open = false;
        let picker_cancel: Option<&str> = with_owned_modal_flag(&mut dialog_open, || None).unwrap();
        assert_eq!(picker_cancel, None);
        assert!(!dialog_open);

        let error_result: Result<(), &'static str> =
            with_owned_modal_flag(&mut dialog_open, || Err("synthetic error")).unwrap();
        assert_eq!(error_result, Err("synthetic error"));
        assert!(!dialog_open);

        let close_cancel: Option<bool> =
            with_owned_modal_flag(&mut dialog_open, || Some(false)).unwrap();
        assert_eq!(close_cancel, Some(false));
        assert!(!dialog_open);
    }

    #[test]
    fn focused_callback_is_diagnostic_only_while_the_owned_modal_is_open() {
        assert!(modal_window_event_is_observable(
            true,
            &WindowEvent::Focused(false)
        ));
        assert!(!modal_canonical_capture_permitted(true));
        assert!(!modal_window_event_is_observable(
            true,
            &WindowEvent::CloseRequested
        ));
        assert!(modal_canonical_capture_permitted(false));
    }
}

#[cfg(test)]
mod correction_pane_pointer_owner_tests {
    use super::{
        CORRECTION_PANE_PADDING_PX, CORRECTION_PANE_ROW_HEIGHT_PX, CanvasOrigin,
        CorrectionPaneAction, CorrectionPaneLayout, DirectUiPointerOwnerTracker,
        DirectUiPointerRoute, GdiTextAdvanceCache, MAX_UI_POINTER_OWNERS,
        correction_action_hit_targets, correction_format_hit_targets,
        correction_pane_action_at_client_layout, correction_pane_contains_client_point,
        correction_pane_left_edge, direct_screen_point_in_correction_pane,
        modal_mouse_input_is_owned, project_action_hit_targets, should_process_winit_mouse_input,
    };
    use crate::export::{ExportFormat, ExportFormats};
    use crate::win32_pointer::{CaptureMode, MouseMessageOrigin, PointerMessageKind};

    #[test]
    fn direct_pointer_owner_is_frozen_at_down_when_gesture_crosses_pane() {
        let mut owners = DirectUiPointerOwnerTracker::default();
        let canvas_key = (0x1111, 7);
        let pane_key = (0x2222, 8);

        assert_eq!(
            owners.route_down(canvas_key, false, None),
            DirectUiPointerRoute::Canvas
        );
        assert!(owners.has_active_canvas_pointer());
        // A canvas-owned gesture stays with CanvasInputTracker when later
        // updates cross the side-pane area.
        assert_eq!(
            owners.route_continuation(canvas_key, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::Canvas, None)
        );
        assert_eq!(
            owners.route_continuation(
                canvas_key,
                PointerMessageKind::Up,
                Some(CorrectionPaneAction::Convert)
            ),
            (DirectUiPointerRoute::Canvas, None)
        );
        assert!(!should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            false,
            false,
            true,
        ));
        assert!(!should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            true,
            false,
            false,
        ));
        assert!(!owners.has_active_canvas_pointer());

        assert_eq!(
            owners.route_down(pane_key, true, Some(CorrectionPaneAction::Save)),
            DirectUiPointerRoute::Unowned
        );
        assert!(owners.has_pending_action(CorrectionPaneAction::Save));
        // A UI-owned down remains raw/non-stroke even after moving over canvas.
        assert_eq!(
            owners.route_continuation(pane_key, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::Unowned, None)
        );
        assert_eq!(
            owners.route_continuation(
                pane_key,
                PointerMessageKind::Up,
                Some(CorrectionPaneAction::Save)
            ),
            (
                DirectUiPointerRoute::Unowned,
                Some(CorrectionPaneAction::Save)
            )
        );
        assert_eq!(
            owners.route_continuation(pane_key, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::Canvas, None)
        );
        assert!(!owners.has_pending_action(CorrectionPaneAction::Save));
    }

    #[test]
    fn modal_pointer_stays_quarantined_through_up_until_a_fresh_down() {
        let mut owners = DirectUiPointerOwnerTracker::default();
        let key = (0xCAFE, 31);
        assert!(owners.retain_modal_contacts(&[key], &[key], &[31]));
        assert!(owners.has_active_contact());

        assert_eq!(
            owners.route_continuation(key, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::ModalOwned, None)
        );
        assert_eq!(
            owners.route_continuation(key, PointerMessageKind::Up, None),
            (DirectUiPointerRoute::ModalOwned, None)
        );
        assert!(!owners.has_active_contact());
        // A late direct update is still part of the modal-owned contact.
        assert_eq!(
            owners.route_continuation(key, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::ModalOwned, None)
        );

        // Only a fresh native Down clears the contact quarantine. Promoted
        // mouse events for the same native pointer remain suppressed through
        // that stroke's Up and are released only by their own mouse Up.
        assert_eq!(
            owners.route_down(key, false, None),
            DirectUiPointerRoute::Canvas
        );
        assert_eq!(
            owners.route_continuation(key, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::Canvas, None)
        );
        assert_eq!(
            owners.route_continuation(key, PointerMessageKind::Up, None),
            (DirectUiPointerRoute::Canvas, None)
        );
        assert!(owners.has_modal_pointer_id(31));
        assert!(!should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 31 },
            owners.has_active_canvas_pointer() || owners.has_modal_pointer_id(31),
            false,
            false,
        ));
        owners.consume_modal_mouse_suppression(31);
        assert!(!owners.has_modal_pointer_id(31));
    }

    #[test]
    fn modal_mouse_promotions_from_pen_and_touch_stay_owned_until_fresh_down() {
        let mut owners = DirectUiPointerOwnerTracker::default();
        assert!(owners.reconcile_modal_pointer_ids(&[], &[45]));
        assert!(modal_mouse_input_is_owned(
            &owners,
            MouseMessageOrigin::PenPromoted { cursor_id: 45 }
        ));
        assert!(modal_mouse_input_is_owned(
            &owners,
            MouseMessageOrigin::TouchPromoted { cursor_id: 45 }
        ));
        assert!(!modal_mouse_input_is_owned(
            &owners,
            MouseMessageOrigin::Unknown
        ));

        assert_eq!(
            owners.route_down((0x45, 45), false, None),
            DirectUiPointerRoute::Canvas
        );
        assert!(modal_mouse_input_is_owned(
            &owners,
            MouseMessageOrigin::PenPromoted { cursor_id: 45 }
        ));
        owners.consume_modal_mouse_suppression(45);
        assert!(!modal_mouse_input_is_owned(
            &owners,
            MouseMessageOrigin::PenPromoted { cursor_id: 45 }
        ));
    }

    #[test]
    fn pointer_owner_capacity_fails_closed_instead_of_reassigning_a_ui_gesture() {
        let mut owners = DirectUiPointerOwnerTracker::default();
        for pointer_id in 0..u32::try_from(MAX_UI_POINTER_OWNERS).unwrap() {
            assert_eq!(
                owners.route_down(
                    (isize::try_from(pointer_id).unwrap(), pointer_id),
                    true,
                    None,
                ),
                DirectUiPointerRoute::Unowned
            );
        }
        let overflow = (isize::MAX, u32::MAX);
        assert_eq!(
            owners.route_down(overflow, true, None),
            DirectUiPointerRoute::Unowned
        );
        assert_eq!(
            owners.route_continuation(overflow, PointerMessageKind::Update, None),
            (DirectUiPointerRoute::Unowned, None)
        );
        assert_eq!(
            owners.route_down((isize::MAX - 1, u32::MAX - 1), true, None),
            DirectUiPointerRoute::CapacityExceeded
        );
        assert_eq!(
            owners.route_continuation(overflow, PointerMessageKind::Up, None),
            (DirectUiPointerRoute::Unowned, None)
        );
    }

    #[test]
    fn correction_pane_hit_test_uses_the_captured_physical_client_frame() {
        let origin = CanvasOrigin {
            x_screen_px: 1_000,
            y_screen_px: 2_000,
        };
        let size = (1_200, 700);
        assert!(direct_screen_point_in_correction_pane(
            (1_840, 2_000),
            origin,
            size
        ));
        assert!(!direct_screen_point_in_correction_pane(
            (1_839, 2_000),
            origin,
            size
        ));
        assert!(!direct_screen_point_in_correction_pane(
            (2_200, 2_000),
            origin,
            size
        ));
        assert!(!direct_screen_point_in_correction_pane(
            (1_840, 2_700),
            origin,
            size
        ));
    }

    #[test]
    fn same_action_real_mouse_after_pen_is_honored_and_confirmed_promotion_is_filtered() {
        let mut actions = vec![CorrectionPaneAction::Convert];
        if should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::Unknown,
            false,
            false,
            false,
        ) {
            actions.push(CorrectionPaneAction::Convert);
        }
        assert_eq!(
            actions,
            vec![CorrectionPaneAction::Convert, CorrectionPaneAction::Convert]
        );
        assert!(!should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            false,
            false,
            true,
        ));
        assert!(should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::TouchPromoted { cursor_id: 9 },
            false,
            false,
            true,
        ));
        assert!(should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::Unknown,
            true,
            false,
            true,
        ));
        assert!(should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            false,
            false,
            false,
        ));
        let mut owners = DirectUiPointerOwnerTracker::default();
        assert_eq!(
            owners.route_down((0x4444, 10), true, Some(CorrectionPaneAction::Convert)),
            DirectUiPointerRoute::Unowned,
        );
        assert!(owners.has_pending_direct_action());
        assert!(!should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            false,
            owners.has_pending_direct_action(),
            false,
        ));
    }

    #[test]
    fn action_hit_targets_follow_measured_labels_and_spacing() {
        let mut measurements = GdiTextAdvanceCache::default();
        let targets = correction_action_hit_targets(
            "[Convert] [Save] [Reset] [Cancel] [Copy] [Export]",
            &mut measurements,
        )
        .unwrap();
        assert_eq!(targets.len(), 6);
        assert_eq!(targets[0].1, CorrectionPaneAction::Convert);
        assert_eq!(targets[1].1, CorrectionPaneAction::Save);
        assert_eq!(targets[2].1, CorrectionPaneAction::Reset);
        assert_eq!(targets[3].1, CorrectionPaneAction::Cancel);
        assert_eq!(targets[4].1, CorrectionPaneAction::Copy);
        assert_eq!(targets[5].1, CorrectionPaneAction::Export);
        assert_eq!(targets[0].0, 0..80);
        assert_eq!(targets[4].0, 272..328);
    }

    #[test]
    fn project_actions_use_measured_native_pane_hit_targets() {
        let label = "[New] [Open]";
        let targets =
            project_action_hit_targets(label, &mut GdiTextAdvanceCache::default()).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].1, CorrectionPaneAction::NewProject);
        assert_eq!(targets[1].1, CorrectionPaneAction::OpenProject);

        let layout = CorrectionPaneLayout {
            project_action_row: Some(2),
            project_action_hit_targets: targets.clone(),
            ..CorrectionPaneLayout::default()
        };
        let open_x = 600 + CORRECTION_PANE_PADDING_PX + targets[1].0.start + 1;
        let open_y = CORRECTION_PANE_PADDING_PX + CORRECTION_PANE_ROW_HEIGHT_PX * 2 + 1;
        assert_eq!(
            correction_pane_action_at_client_layout(open_x, open_y, (960, 720), &layout),
            Some(CorrectionPaneAction::OpenProject)
        );
    }

    #[test]
    fn format_selection_hit_targets_are_visible_and_accessible_in_the_pane() {
        let formats = ExportFormats::DEFAULT;
        assert_eq!(formats.selected_names(), "Markdown, HTML");
        let label = "[MD*] [HTML*] [DOCX] [PDF]";
        let targets =
            correction_format_hit_targets(label, formats, &mut GdiTextAdvanceCache::default())
                .unwrap();
        assert_eq!(targets.len(), 4);
        assert_eq!(targets[0].1, CorrectionPaneAction::ToggleMarkdown);
        assert_eq!(targets[1].1, CorrectionPaneAction::ToggleHtml);
        assert_eq!(targets[2].1, CorrectionPaneAction::ToggleDocx);
        assert_eq!(targets[3].1, CorrectionPaneAction::TogglePdf);

        let layout = CorrectionPaneLayout {
            format_row: Some(1),
            format_hit_targets: targets.clone(),
            ..CorrectionPaneLayout::default()
        };
        let pdf_x = 600 + CORRECTION_PANE_PADDING_PX + targets[3].0.start + 1;
        let pdf_y = CORRECTION_PANE_PADDING_PX + CORRECTION_PANE_ROW_HEIGHT_PX + 1;
        assert_eq!(
            correction_pane_action_at_client_layout(pdf_x, pdf_y, (960, 720), &layout),
            Some(CorrectionPaneAction::TogglePdf)
        );

        let mut selected = formats;
        assert!(selected.toggle(ExportFormat::Pdf));
        assert_eq!(selected.selected_names(), "Markdown, HTML, PDF");
        assert!(ExportFormat::Pdf.ui_label(selected.pdf).contains('*'));

        let mut only_pdf = ExportFormats {
            markdown: false,
            html: false,
            docx: false,
            pdf: true,
        };
        assert!(!only_pdf.toggle(ExportFormat::Pdf));
        assert_eq!(
            only_pdf,
            ExportFormats {
                markdown: false,
                html: false,
                docx: false,
                pdf: true,
            }
        );
    }

    #[test]
    fn pane_hit_bounds_match_render_width_and_reject_off_client_releases() {
        for (width, expected_left) in [(0, 0), (1, 0), (359, 0), (360, 0), (960, 600)] {
            assert_eq!(correction_pane_left_edge(width), expected_left);
            assert!(!correction_pane_contains_client_point(-1, 20, width, 80));
            assert!(!correction_pane_contains_client_point(width, 20, width, 80));
            assert_eq!(
                correction_pane_contains_client_point(expected_left, 20, width, 80),
                width > 0,
            );
        }

        let width = 1_i64;
        let off_client_x = -200_i64;
        let naive_left = width - 360;
        let naive_offset =
            i32::try_from(off_client_x - naive_left - i64::from(CORRECTION_PANE_PADDING_PX))
                .unwrap();
        assert_eq!(naive_offset, 147);
        let measured_actions = correction_action_hit_targets(
            "[Convert] [Save] [Reset] [Cancel] [Copy] [Export]",
            &mut GdiTextAdvanceCache::default(),
        )
        .unwrap();
        assert_eq!(measured_actions[2].1, CorrectionPaneAction::Reset);
        assert!(measured_actions[2].0.contains(&naive_offset));

        let origin = CanvasOrigin {
            x_screen_px: 100,
            y_screen_px: 200,
        };
        let release_point = ((origin.x_screen_px - 200) as i32, 220);
        assert!(!direct_screen_point_in_correction_pane(
            release_point,
            origin,
            (1, 80),
        ));
        let action_at_release = correction_pane_contains_client_point(off_client_x, 20, width, 80)
            .then_some(CorrectionPaneAction::Reset);
        let mut owners = DirectUiPointerOwnerTracker::default();
        let key = (0x3333, 9);
        assert_eq!(
            owners.route_down(key, true, Some(CorrectionPaneAction::Reset)),
            DirectUiPointerRoute::Unowned,
        );
        assert_eq!(
            owners.route_continuation(key, PointerMessageKind::Up, action_at_release),
            (DirectUiPointerRoute::Unowned, None),
        );
    }
}

#[cfg(test)]
mod correction_pane_scroll_tests {
    use super::{
        CORRECTION_PANE_ROW_HEIGHT_PX, CanvasViewport, CorrectionPaneLayout,
        CorrectionPaneScrollOffsets, CorrectionPaneTextSection, GdiTextAdvanceCache,
        InlineEditorField, append_pane_line, append_scrolled_measured_rows,
        correction_editor_scroll_offset_for_caret, correction_pane_scroll_offset,
        correction_pane_visible_row_count, inline_editor_cursor_at, inline_text_editor_line,
        measured_editor_display_rows, measured_pane_text_rows, scroll_view_range,
    };
    use crate::correction::CorrectionTextEditor;

    #[test]
    fn section_scroll_reaches_provider_effective_and_draft_ends_without_editing() {
        let provider = format!(
            "PROVIDER-HEAD-{}-MIDDLE-{}-PROVIDER-TAIL",
            "p".repeat(48),
            "q".repeat(48)
        );
        let effective = format!(
            "ORIGINAL-HEAD-{}-MIDDLE-{}-EFFECTIVE-TAIL",
            "e".repeat(48),
            "f".repeat(50)
        );
        let draft_text = format!(
            "DRAFT-HEAD-{}-MIDDLE-{}-DRAFT-TAIL",
            "d".repeat(72),
            "x".repeat(72)
        );
        let editor = CorrectionTextEditor::new(&draft_text).unwrap();
        let draft_before = editor.text().to_owned();
        let viewport = CanvasViewport::default();
        let zoom_before = viewport.zoom();
        let pan_before = viewport.pan();
        let mut measurements = GdiTextAdvanceCache::default();

        let provider_rows = measured_pane_text_rows(&provider, 64, &mut measurements).unwrap();
        let effective_rows = measured_pane_text_rows(&effective, 64, &mut measurements).unwrap();
        let draft_rows = measured_editor_display_rows(&editor, 64, &mut measurements).unwrap();
        let provider_first = scroll_view_range(provider_rows.len(), 3, 0);
        let provider_last = scroll_view_range(provider_rows.len(), 3, usize::MAX);
        assert!(
            provider_rows[provider_first]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("PROVIDER-HEAD")
        );
        assert!(
            provider_rows[provider_last]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("PROVIDER-TAIL")
        );
        assert!(
            provider_rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("MIDDLE")
        );

        let effective_first = scroll_view_range(effective_rows.len(), 2, 0);
        let effective_last = scroll_view_range(effective_rows.len(), 2, usize::MAX);
        assert!(
            effective_rows[effective_first]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("ORIGINAL-HEAD")
        );
        assert_eq!(
            effective_rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>(),
            effective
        );
        assert!(
            effective_rows[effective_last]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("EFFECTIVE-TAIL")
        );

        let draft_first = scroll_view_range(draft_rows.len(), 4, 0);
        let draft_last = scroll_view_range(draft_rows.len(), 4, usize::MAX);
        assert!(
            draft_rows[draft_first]
                .iter()
                .map(|row| row.0.as_str())
                .collect::<String>()
                .contains("DRAFT-HEAD")
        );
        assert!(
            draft_rows[draft_last]
                .iter()
                .map(|row| row.0.as_str())
                .collect::<String>()
                .contains("DRAFT-TAIL")
        );

        let mut offsets = CorrectionPaneScrollOffsets::default();
        let max_provider_offset = provider_rows.len().saturating_sub(3);
        offsets.set(
            CorrectionPaneTextSection::ProviderOutput,
            correction_pane_scroll_offset(0, -1.0, max_provider_offset),
        );
        assert_eq!(offsets.get(CorrectionPaneTextSection::ProviderOutput), 1);
        assert_eq!(viewport.zoom(), zoom_before);
        assert_eq!(viewport.pan(), pan_before);
        assert_eq!(editor.text(), draft_before);

        let mut top_layout = CorrectionPaneLayout::default();
        append_scrolled_measured_rows(
            &mut top_layout,
            CorrectionPaneTextSection::ProviderOutput,
            &provider_rows,
            3,
            0,
        );
        let top_actions = append_pane_line(
            &mut top_layout,
            "[Convert] [Save] [Reset] [Cancel] [Copy] [Export]".to_owned(),
        );
        let top_config = append_pane_line(&mut top_layout, "[Load config]".to_owned());

        let mut bottom_layout = CorrectionPaneLayout::default();
        append_scrolled_measured_rows(
            &mut bottom_layout,
            CorrectionPaneTextSection::ProviderOutput,
            &provider_rows,
            3,
            usize::MAX,
        );
        let bottom_actions = append_pane_line(
            &mut bottom_layout,
            "[Convert] [Save] [Reset] [Cancel] [Copy] [Export]".to_owned(),
        );
        let bottom_config = append_pane_line(&mut bottom_layout, "[Load config]".to_owned());
        assert_eq!(top_actions, bottom_actions);
        assert_eq!(top_config, bottom_config);
        assert!(correction_pane_visible_row_count(720) >= bottom_layout.lines.len());
    }

    #[test]
    fn wheel_scroll_offsets_are_bounded_in_both_directions() {
        assert_eq!(correction_pane_scroll_offset(0, 1.0, 9), 0);
        assert_eq!(correction_pane_scroll_offset(4, 2.0, 9), 2);
        assert_eq!(correction_pane_scroll_offset(8, -4.0, 9), 9);
        assert_eq!(correction_pane_scroll_offset(9, -4.0, 9), 9);
    }

    #[test]
    fn draft_caret_recenters_after_read_only_browsing() {
        assert_eq!(correction_editor_scroll_offset_for_caret(0, 9, 10, 4), 6);
        assert_eq!(correction_editor_scroll_offset_for_caret(6, 4, 10, 4), 4);
        assert_eq!(correction_editor_scroll_offset_for_caret(6, 7, 10, 4), 6);
    }

    #[test]
    fn measured_editor_rows_drive_up_down_shift_selection_and_caret_view() {
        let text = format!("a👩‍💻{}", "b".repeat(20));
        let mut editor = CorrectionTextEditor::new(&text).unwrap();
        let mut measurements = GdiTextAdvanceCache::default();
        let rows = measured_editor_display_rows(&editor, 64, &mut measurements).unwrap();
        let ranges = rows
            .iter()
            .map(|(_, range, _)| range.clone())
            .collect::<Vec<_>>();
        assert_eq!(ranges, vec![0..5, 5..10, 10..15, 15..20, 20..22]);

        editor.set_cursor_grapheme(6);
        editor.move_cursor_on_visual_rows(&ranges, -1, false);
        assert_eq!(editor.cursor_grapheme(), 1);
        editor.move_cursor_on_visual_rows(&ranges, 1, false);
        assert_eq!(editor.cursor_grapheme(), 6);

        editor.set_cursor_grapheme(1);
        editor.move_cursor_on_visual_rows(&ranges, 1, true);
        assert_eq!(editor.cursor_grapheme(), 6);
        assert_eq!(editor.selection_graphemes(), Some(1..6));
        assert!(editor.selection_graphemes().is_some_and(|range| {
            range.start <= editor.grapheme_count() && range.end <= editor.grapheme_count()
        }));
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "guarded hosted Windows GDI pane measurement and scroll fixture"]
    fn gdi_measurement_keeps_wide_vietnamese_nfd_text_reachable_at_minimum_pane_width() {
        super::require_native_ui_test_opt_in();
        let class_name: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
        let title: Vec<u16> = "LassoInk pane measurement fixture"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: a null module handle requests the current module; no pointer is retained.
        let instance = unsafe {
            windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null())
        };
        assert_ne!(instance, 0);
        // SAFETY: STATIC is a built-in window class and the test owns the resulting HWND.
        let hwnd = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                960,
                720,
                0,
                0,
                instance,
                std::ptr::null(),
            )
        };
        assert_ne!(hwnd, 0);

        let mut measurements = GdiTextAdvanceCache::default();
        measurements.set_hwnd(Some(hwnd as isize));
        // SAFETY: hwnd is the live fixture window; GetDC is paired with ReleaseDC below.
        let hdc = unsafe { windows_sys::Win32::Graphics::Gdi::GetDC(hwnd) };
        assert_ne!(hdc, 0);
        // SAFETY: TEXTMETRICW is integer output storage and hdc is live.
        let mut font_metrics: windows_sys::Win32::Graphics::Gdi::TEXTMETRICW =
            unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe { windows_sys::Win32::Graphics::Gdi::GetTextMetricsW(hdc, &mut font_metrics) },
            0
        );
        assert!(font_metrics.tmHeight <= CORRECTION_PANE_ROW_HEIGHT_PX);
        // SAFETY: hdc was acquired from this exact hwnd above.
        assert_ne!(
            unsafe { windows_sys::Win32::Graphics::Gdi::ReleaseDC(hwnd, hdc) },
            0
        );
        let wide = measurements.advances("WWWW").unwrap();
        let narrow = measurements.advances("iiii").unwrap();
        assert!(
            wide.last().copied().unwrap_or_default() > narrow.last().copied().unwrap_or_default()
        );
        let action_label = "[Convert] [Save] [Reset] [Cancel] [Copy] [Export]";
        assert!(
            measurements
                .advances(action_label)
                .unwrap()
                .last()
                .copied()
                .unwrap_or_default()
                <= 336,
            "measured action buttons must fit the 960-pixel minimum pane"
        );

        let path_text = format!("C:\\Users\\{}", "W".repeat(100));
        let mut path_editor = CorrectionTextEditor::new(&path_text).unwrap();
        path_editor.set_cursor_grapheme(path_editor.grapheme_count());
        let (path_line, path_layout) = inline_text_editor_line(
            "Config path: ",
            &path_editor,
            InlineEditorField::ProviderConfigPath,
            336,
            &mut measurements,
        )
        .unwrap();
        assert!(path_layout.visible_graphemes.start > 0);
        assert_eq!(
            path_layout.visible_graphemes.end,
            path_editor.grapheme_count()
        );
        assert!(
            path_layout.boundary_x[0] > 0,
            "measured prefix width must be included"
        );
        assert!(
            path_layout
                .boundary_x
                .get(path_layout.visible_graphemes.end - path_layout.visible_graphemes.start)
                .is_some()
        );
        let mut inline_layout = CorrectionPaneLayout::default();
        inline_layout.inline_editor_rows.push(path_layout.clone());
        assert_eq!(
            inline_editor_cursor_at(
                &inline_layout,
                path_layout.field,
                path_layout.row_index,
                *path_layout.boundary_x.last().unwrap(),
            ),
            Some(path_editor.grapheme_count()),
        );
        assert!(
            measurements
                .advances(&path_line)
                .unwrap()
                .last()
                .copied()
                .unwrap_or_default()
                <= 336
        );

        let text = format!(
            "VIETNAMESE-NFD-HEAD {} MIDDLE {} TAIL-NFD-END",
            "W".repeat(70),
            "e\u{301}".repeat(70),
        );
        let rows = measured_pane_text_rows(&text, 336, &mut measurements).unwrap();
        assert!(rows.len() > 3);
        assert_eq!(
            rows.iter().map(|row| row.text.as_str()).collect::<String>(),
            text
        );
        let head = scroll_view_range(rows.len(), 3, 0);
        let tail = scroll_view_range(rows.len(), 3, usize::MAX);
        assert!(
            rows[head]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("VIETNAMESE-NFD-HEAD")
        );
        assert!(
            rows[tail]
                .iter()
                .map(|row| row.text.as_str())
                .collect::<String>()
                .contains("TAIL-NFD-END")
        );

        // SAFETY: hwnd is the owned fixture window created immediately above.
        let destroyed = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd) };
        assert_ne!(destroyed, 0);
    }
}

#[cfg(test)]
mod correction_text_routing_tests {
    use super::{
        CorrectionPaneFocus, ElementState, allows_keyboard_text,
        focused_text_measurement_allows_input, is_control_alt_shortcut,
        should_insert_keyboard_text, should_process_focused_text_key,
    };

    #[test]
    fn altgr_character_input_is_not_mistaken_for_a_control_shortcut() {
        assert!(is_control_alt_shortcut(true, true, false));
        assert!(!is_control_alt_shortcut(true, true, true));
        assert!(allows_keyboard_text(true, true, true));
        assert!(!allows_keyboard_text(true, true, false));
        assert!(allows_keyboard_text(false, false, false));
        assert!(should_insert_keyboard_text(
            false, false, false, false, true
        ));
        assert!(!should_insert_keyboard_text(
            false, false, false, true, true
        ));
        assert!(should_insert_keyboard_text(true, true, true, false, true));
    }

    #[test]
    fn focused_text_fields_process_repeated_pressed_key_events() {
        assert!(should_process_focused_text_key(ElementState::Pressed, true));
        assert!(should_process_focused_text_key(
            ElementState::Pressed,
            false
        ));
        assert!(!should_process_focused_text_key(
            ElementState::Released,
            true
        ));
        assert!(should_insert_keyboard_text(
            false, false, false, false, true
        ));
    }

    #[test]
    fn focused_text_input_waits_for_live_measurement() {
        assert!(!focused_text_measurement_allows_input(
            CorrectionPaneFocus::CorrectionEditor,
            false,
        ));
        assert!(!focused_text_measurement_allows_input(
            CorrectionPaneFocus::ProviderConfigPath,
            false,
        ));
        assert!(!focused_text_measurement_allows_input(
            CorrectionPaneFocus::ProviderId,
            false,
        ));
        assert!(!focused_text_measurement_allows_input(
            CorrectionPaneFocus::ExportPath,
            false,
        ));
        assert!(focused_text_measurement_allows_input(
            CorrectionPaneFocus::ProviderConfigPath,
            true,
        ));
    }

    #[test]
    fn only_explicit_editor_fields_receive_text_focus() {
        assert!(!CorrectionPaneFocus::None.is_text_field());
        assert!(CorrectionPaneFocus::CorrectionEditor.is_text_field());
        assert!(CorrectionPaneFocus::ProviderConfigPath.is_text_field());
        assert!(CorrectionPaneFocus::ProviderId.is_text_field());
        assert!(CorrectionPaneFocus::ExportPath.is_text_field());
    }
}

#[cfg(test)]
mod canvas_focus_cancel_tests {
    use super::cancel_mouse_canvas_gestures;

    #[test]
    fn focus_loss_clears_drag_and_cursor_anchors_before_a_later_release() {
        let mut cursor = Some((40.0, 50.0));
        let mut selection_drag_start = Some((20.0, 25.0));
        let mut move_drag_start = Some((30.0, 35.0));
        let mut pan_drag_last = Some((40.0, 50.0));

        assert!(cancel_mouse_canvas_gestures(
            &mut cursor,
            &mut selection_drag_start,
            &mut move_drag_start,
            &mut pan_drag_last,
        ));
        assert_eq!(cursor, None);
        assert_eq!(selection_drag_start, None);
        assert_eq!(move_drag_start, None);
        assert_eq!(pan_drag_last, None);

        // A later mouse release has no remembered move origin and therefore
        // cannot enqueue a stale Move action or jump after focus returns.
        assert!(move_drag_start.take().is_none());
    }
}

#[cfg(test)]
mod convert_controller_tests {
    use super::{
        CaptureMode, CloseState, ControlledStallTrigger, CorrectionPaneFocus,
        CorrectionPaneScrollOffsets, CorrectionTextEditor, DirectUiPointerOwnerTracker,
        GdiTextAdvanceCache, ModifiersState, PendingConvert, PendingConvertPhase, PendingExport,
        PendingExportProjectionContext, PendingExportSource, PendingRecordCursor, ProbeApp,
        ProbeState, WintabCapture, convert_context_matches, convert_phase_is_persisting,
        convert_provider_failure_message, export_context_matches,
    };
    use crate::{
        canvas::{
            CanvasInputTracker, CanvasScene, CanvasToolGestureTracker, CanvasViewport,
            DirectCaptureEvent, PROVISIONAL_DIRECT_SOURCE_API,
        },
        journal::{
            JournalHeader, JournalWriter, PhysicalSample, ProjectionInkBindingV1,
            ProjectionProviderProvenanceV1, ProjectionStrokeRangeV1, ProjectionStrokeViewV1,
            RawPosition, RecognitionCandidateV1, RecognitionProjectionV1, StrokeRef,
            StrokeViewFrame, read_journal,
        },
        project_runtime::ProjectWriterHandle,
        provider_protocol::{ProviderErrorKind, ProviderPhase},
    };
    use std::{
        cell::RefCell,
        fs,
        path::PathBuf,
        process,
        rc::Rc,
        sync::{Arc, atomic::AtomicBool},
        time::{Duration, Instant},
    };

    fn selected_stroke(stroke_id: &str) -> StrokeRef {
        StrokeRef {
            journal_id: "convert-controller-project".to_owned(),
            session_id: "convert-controller-session".to_owned(),
            source_api: "direct-wm-pointer-pen-history".to_owned(),
            device_id: Some("session-scoped-device-1".to_owned()),
            pointer_id: Some(1),
            stroke_id: stroke_id.to_owned(),
        }
    }

    fn pending(stroke: StrokeRef, phase: PendingConvertPhase) -> PendingConvert {
        PendingConvert {
            generation: 3,
            project_generation: 7,
            view_generation: 11,
            cancelled: false,
            selected_strokes_in_ui_order: vec![stroke],
            line_id: "line-1".to_owned(),
            request: None,
            ink_binding: None,
            generated_raster: None,
            phase,
        }
    }

    #[test]
    fn convert_context_requires_same_project_view_selection_and_committed_capture() {
        let stroke = selected_stroke("selected");
        let ticket = pending(stroke.clone(), PendingConvertPhase::Transitioning);
        assert!(convert_context_matches(
            &ticket,
            7,
            11,
            Some(std::slice::from_ref(&stroke)),
            false,
        ));

        // Project close/reopen advances the project generation and invalidates
        // a result even when the same StrokeRef still appears selected.
        assert!(!convert_context_matches(
            &ticket,
            8,
            11,
            Some(std::slice::from_ref(&stroke)),
            false,
        ));
        assert!(!convert_context_matches(
            &ticket,
            7,
            12,
            Some(std::slice::from_ref(&stroke)),
            false,
        ));

        let changed_selection = selected_stroke("other");
        assert!(!convert_context_matches(
            &ticket,
            7,
            11,
            Some(std::slice::from_ref(&changed_selection)),
            false,
        ));
        assert!(!convert_context_matches(&ticket, 7, 11, None, false));
        assert!(!convert_context_matches(
            &ticket,
            7,
            11,
            Some(std::slice::from_ref(&stroke)),
            true,
        ));
    }

    #[test]
    fn export_context_requires_same_project_view_projection_binding_and_selection() {
        let stroke = selected_stroke("export-selected");
        let binding = ProjectionInkBindingV1 {
            journal_id: stroke.journal_id.clone(),
            logical_revision: 1,
            last_sequence: 3,
            region_id: "export-region".to_owned(),
            line_id: Some("export-line".to_owned()),
            input_view_id: "input-view-v1-0000000000000001".to_owned(),
            ink_binding_sha256: "a".repeat(64),
            selected_strokes: vec![stroke.clone()],
            source_sample_sequences: vec![2],
            stroke_views: Vec::new(),
        };
        let pending = PendingExport {
            batch_id: 4,
            target_path: PathBuf::from(r"C:\exports\new-bundle"),
            formats: crate::export::ExportFormats::DEFAULT,
            source: PendingExportSource::Projection {
                projection_id: "export-projection".to_owned(),
                ink_binding: binding.clone(),
            },
            read_only_lease: None,
            selected_strokes: vec![stroke.clone()],
            project_generation: 7,
            view_generation: 11,
            cancelled: Arc::new(AtomicBool::new(false)),
            result_receiver: None,
            worker: None,
            completed_result: None,
        };

        assert!(export_context_matches(
            &pending,
            7,
            11,
            Some("export-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&stroke)),
        ));
        assert!(!export_context_matches(
            &pending,
            8,
            11,
            Some("export-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&stroke)),
        ));
        assert!(!export_context_matches(
            &pending,
            7,
            12,
            Some("export-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&stroke)),
        ));
        assert!(!export_context_matches(
            &pending,
            7,
            11,
            Some("new-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&stroke)),
        ));
        let mut changed_binding = binding.clone();
        changed_binding.logical_revision = changed_binding.logical_revision.saturating_add(1);
        assert!(!export_context_matches(
            &pending,
            7,
            11,
            Some("export-projection"),
            Some(&changed_binding),
            Some(std::slice::from_ref(&stroke)),
        ));
        let changed_stroke = selected_stroke("changed-selection");
        assert!(!export_context_matches(
            &pending,
            7,
            11,
            Some("export-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&changed_stroke)),
        ));

        let ink_only_pending = PendingExport {
            batch_id: 5,
            target_path: PathBuf::from(r"C:\exports\ink-only-bundle"),
            formats: crate::export::ExportFormats::DEFAULT,
            source: PendingExportSource::InkOnly {
                prior_projection: None,
            },
            read_only_lease: None,
            selected_strokes: vec![stroke.clone()],
            project_generation: 7,
            view_generation: 11,
            cancelled: Arc::new(AtomicBool::new(false)),
            result_receiver: None,
            worker: None,
            completed_result: None,
        };
        assert!(export_context_matches(
            &ink_only_pending,
            7,
            11,
            None,
            None,
            Some(std::slice::from_ref(&stroke)),
        ));
        assert!(!export_context_matches(
            &ink_only_pending,
            7,
            11,
            Some("projection-appeared"),
            Some(&binding),
            Some(std::slice::from_ref(&stroke)),
        ));

        let ink_only_with_prior_session = PendingExport {
            batch_id: 6,
            target_path: PathBuf::from(r"C:\exports\other-region-bundle"),
            formats: crate::export::ExportFormats::DEFAULT,
            source: PendingExportSource::InkOnly {
                prior_projection: Some(PendingExportProjectionContext {
                    projection_id: "export-projection".to_owned(),
                    ink_binding: binding.clone(),
                }),
            },
            read_only_lease: None,
            selected_strokes: vec![changed_stroke.clone()],
            project_generation: 7,
            view_generation: 11,
            cancelled: Arc::new(AtomicBool::new(false)),
            result_receiver: None,
            worker: None,
            completed_result: None,
        };
        assert!(export_context_matches(
            &ink_only_with_prior_session,
            7,
            11,
            Some("export-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&changed_stroke)),
        ));
        assert!(!export_context_matches(
            &ink_only_with_prior_session,
            7,
            11,
            Some("replacement-projection"),
            Some(&binding),
            Some(std::slice::from_ref(&changed_stroke)),
        ));
        assert!(!export_context_matches(
            &ink_only_with_prior_session,
            7,
            11,
            Some("export-projection"),
            Some(&changed_binding),
            Some(std::slice::from_ref(&changed_stroke)),
        ));
    }

    #[test]
    fn queued_durable_projection_is_not_cancelled_with_provider_work() {
        assert!(!convert_phase_is_persisting(
            &PendingConvertPhase::Transitioning
        ));
        assert!(!convert_phase_is_persisting(
            &PendingConvertPhase::SnapshotForPreparation { batch_id: 1 }
        ));
        assert!(convert_phase_is_persisting(
            &PendingConvertPhase::Persisting { batch_id: 2 }
        ));
    }

    #[test]
    fn provider_timeout_remains_visible_without_a_fallback() {
        assert_eq!(
            convert_provider_failure_message(&ProviderErrorKind::TimedOut(
                ProviderPhase::Recognition
            )),
            "Convert provider timed out; no fallback was attempted"
        );
    }

    #[test]
    fn saturated_convert_projection_retries_once_after_drain_then_capture_continues() {
        let path = std::env::temp_dir().join(format!(
            "lassoink-controller-queue-retry-{}.inkj",
            process::id()
        ));
        let journal_id = "convert-controller-project";
        let session_id = "convert-controller-session";
        let mut journal_writer = JournalWriter::create(
            path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("config-a".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        let target = selected_stroke("queue-selected");
        let frame = StrokeViewFrame::default();
        let source_sample = PhysicalSample {
            session_id: target.session_id.clone(),
            source_api: target.source_api.clone(),
            source_device_id: target.device_id.clone(),
            pointer_id: target.pointer_id,
            stroke_id: Some(target.stroke_id.clone()),
            source_sequence: 1,
            config_id: Some("config-a".to_owned()),
            app_arrival_elapsed_ns: 2,
            position: Some(RawPosition {
                coordinate_space: "windows-screen-coordinates".to_owned(),
                units: "screen-pixel".to_owned(),
                x_raw: 50,
                y_raw: 60,
            }),
            pressure: None,
            native_timestamp: None,
            contact_range_state: Some("contact".to_owned()),
            button_state_raw: None,
            tilt_x_raw: None,
            tilt_y_raw: None,
            rotation_raw: None,
            raw_payload: vec![0xC1],
        };
        journal_writer
            .start_stroke(target.clone(), frame, 1)
            .unwrap();
        let sample_sequence = journal_writer.append_sample(source_sample.clone()).unwrap();
        journal_writer.commit_stroke(target.clone(), 3).unwrap();
        let state = journal_writer.replay_state().clone();
        let mut scene = CanvasScene::from_journal(&state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target.clone())).unwrap();
        let project_writer = ProjectWriterHandle::spawn(journal_writer).unwrap();

        let probe = Rc::new(RefCell::new(ProbeState::default()));
        let wintab_capture = {
            let mut probe_state = probe.borrow_mut();
            WintabCapture::new(
                CaptureMode::DirectWmPointer,
                Instant::now(),
                &mut probe_state,
            )
        };
        let mut app = ProbeApp {
            window: None,
            focused: None,
            client_size: None,
            last_title: None,
            last_title_update: None,
            startup_error: None,
            capture_mode: CaptureMode::DirectWmPointer,
            app_clock_origin: Instant::now(),
            probe_state: probe,
            wintab: Rc::new(RefCell::new(wintab_capture)),
            wintab_control_observer: None,
            wintab_control_pending: Arc::new(AtomicBool::new(false)),
            session_writer: None,
            session_path: Some(path.with_extension("session.tsv")),
            session_writer_failed: false,
            diagnostics_status: None,
            project_writer: Some(project_writer),
            read_only_project: None,
            project_path: path.clone(),
            project_journal_id: journal_id.to_owned(),
            local_convert_provider: None,
            provider_worker: None,
            pending_convert: None,
            #[cfg(test)]
            last_provider_error_code: None,
            #[cfg(test)]
            injected_modal_observer_poison: false,
            #[cfg(test)]
            poisoned_close_choice_override: None,
            #[cfg(test)]
            project_capacity_close_choice_override: None,
            #[cfg(test)]
            project_window_launch_override: None,
            read_only_gui_observed: None,
            correction_session: None,
            pending_correction: None,
            pending_export: None,
            export_formats: crate::export::ExportFormats::DEFAULT,
            next_correction_id: 1,
            correction_focus: CorrectionPaneFocus::None,
            correction_panel_status: String::new(),
            provider_config_path_editor: CorrectionTextEditor::new("").unwrap(),
            provider_id_editor: CorrectionTextEditor::new("").unwrap(),
            export_path_editor: CorrectionTextEditor::new("").unwrap(),
            direct_ui_pointer_owners: DirectUiPointerOwnerTracker::default(),
            deferred_pane_actions: Vec::new(),
            correction_pane_scroll: CorrectionPaneScrollOffsets::default(),
            pane_text_measurements: GdiTextAdvanceCache::default(),
            correction_editor_browse_mode: false,
            correction_mouse_selection_anchor: None,
            correction_mouse_selecting: false,
            alt_graph_active: false,
            next_convert_generation: 1,
            project_generation: 1,
            convert_view_generation: 0,
            active_session_id: session_id.to_owned(),
            active_config_id: "config-a".to_owned(),
            direct_input_tracker: CanvasInputTracker::default(),
            canvas_tool_gesture_tracker: CanvasToolGestureTracker::default(),
            deferred_canvas_intents: Vec::new(),
            last_project_message_sequence: 0,
            pending_record_cursor: PendingRecordCursor::default(),
            next_project_batch_id: 10,
            deferred_capture_batch: None,
            unwritten_capture_batches: Vec::new(),
            project_capacity_recovery: None,
            project_incomplete_reason: None,
            project_recovery_note: None,
            historical_interrupted_strokes_at_start: 0,
            controlled_stall: ControlledStallTrigger::default(),
            canvas_scene: scene,
            canvas_viewport: CanvasViewport::default(),
            canvas_origin: None,
            canvas_dpi_scale_factor: 1.0,
            canvas_cursor_client: None,
            canvas_modifiers: ModifiersState::empty(),
            canvas_selection_drag_start: None,
            canvas_move_drag_start: None,
            canvas_pan_drag_last: None,
            canvas_status: "queue retry fixture".to_owned(),
            close_state: CloseState::Open,
            close_after_correction_ack: false,
            project_finish_result: None,
            owned_dialog_open: false,
            modal_native_observer: None,
            pending_close_choice_resolution: None,
            poisoned_close_prompt_pending: false,
            poisoned_close_recovery_active: false,
            project_writer_stopped_with_deferred_batch: false,
            deferred_owned_modal_request: None,
        };
        let binding = ProjectionInkBindingV1 {
            journal_id: state.journal_id.clone(),
            logical_revision: state.logical_revision,
            last_sequence: state.last_sequence,
            region_id: "stable-queue-region".to_owned(),
            line_id: Some("line-1".to_owned()),
            input_view_id: "input-view-v1-0000000000000001".to_owned(),
            ink_binding_sha256: "a".repeat(64),
            selected_strokes: vec![target.clone()],
            source_sample_sequences: vec![sample_sequence],
            stroke_views: vec![ProjectionStrokeViewV1 {
                stroke: target.clone(),
                frame,
            }],
        };
        let projection = RecognitionProjectionV1 {
            projection_id: "completed-queue-projection".to_owned(),
            ink: binding,
            provider: ProjectionProviderProvenanceV1 {
                provider_id: "external-raster-provider".to_owned(),
                provider_version: "synthetic-test".to_owned(),
                model_version: None,
                resource_version: None,
                configuration_id: "operator-test-config".to_owned(),
                configuration_fingerprint: "provider-config-v1-fnv64-0000000000000001".to_owned(),
            },
            candidates: vec![RecognitionCandidateV1 {
                rank: 0,
                recognized_text: "synthetic completed result".to_owned(),
                native_score_raw: None,
                stroke_ranges: vec![ProjectionStrokeRangeV1 {
                    stroke: target.clone(),
                    first_journal_sequence: sample_sequence,
                    last_journal_sequence: sample_sequence,
                }],
            }],
            input_modalities: None,
            generated_raster: None,
        };
        for batch_id in 1..=8 {
            app.project_writer
                .as_mut()
                .unwrap()
                .try_snapshot_for_convert(batch_id)
                .unwrap();
        }
        app.pending_convert = Some(PendingConvert {
            generation: 1,
            project_generation: app.project_generation,
            view_generation: app.convert_view_generation,
            cancelled: false,
            selected_strokes_in_ui_order: vec![target.clone()],
            line_id: "line-1".to_owned(),
            request: None,
            ink_binding: None,
            generated_raster: None,
            phase: PendingConvertPhase::QueueProjectionCommit {
                batch_id: 9,
                app_arrival_elapsed_ns: 20,
                projection: Box::new(projection),
            },
        });

        app.poll_convert();
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::QueueProjectionCommit {
                projection,
                batch_id: 9,
                ..
            }) if projection.projection_id == "completed-queue-projection"
        ));

        let drain_deadline = Instant::now() + Duration::from_secs(10);
        while !app.project_writer.as_ref().unwrap().is_idle() {
            app.drain_project_writer_acks();
            assert!(
                Instant::now() < drain_deadline,
                "writer queue did not drain"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        app.poll_convert();
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::Persisting { batch_id: 9 })
        ));

        let continued_target = selected_stroke("queue-capture-continues");
        let continued_sample = PhysicalSample {
            session_id: continued_target.session_id.clone(),
            source_api: continued_target.source_api.clone(),
            source_device_id: continued_target.device_id.clone(),
            pointer_id: continued_target.pointer_id,
            stroke_id: Some(continued_target.stroke_id.clone()),
            source_sequence: 1,
            config_id: Some("config-a".to_owned()),
            app_arrival_elapsed_ns: 21,
            position: Some(RawPosition {
                coordinate_space: "windows-screen-coordinates".to_owned(),
                units: "screen-pixel".to_owned(),
                x_raw: 70,
                y_raw: 80,
            }),
            pressure: None,
            native_timestamp: None,
            contact_range_state: Some("contact".to_owned()),
            button_state_raw: None,
            tilt_x_raw: None,
            tilt_y_raw: None,
            rotation_raw: None,
            raw_payload: vec![0xC2],
        };
        let capture_events = vec![
            DirectCaptureEvent::StrokeStarted {
                target: continued_target.clone(),
                view_frame: frame,
                app_arrival_elapsed_ns: 20,
            },
            DirectCaptureEvent::PhysicalSample(Box::new(continued_sample.clone())),
            DirectCaptureEvent::StrokeCommitRequested {
                target: continued_target,
                app_arrival_elapsed_ns: 22,
            },
        ];
        app.apply_capture_preview_events(&capture_events).unwrap();
        app.project_writer
            .as_mut()
            .unwrap()
            .try_capture_batch(10, capture_events)
            .unwrap();

        let finish_deadline = Instant::now() + Duration::from_secs(10);
        while app.pending_convert.is_some() || !app.project_writer.as_ref().unwrap().is_idle() {
            app.drain_project_writer_acks();
            assert!(
                Instant::now() < finish_deadline,
                "retry/capture ACKs did not finish"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        app.drain_project_writer_acks();
        assert!(app.canvas_status.contains("durably saved as a projection"));
        app.finish_project_writer().unwrap();
        let persisted = read_journal(&path).unwrap();
        assert_eq!(persisted.state.recognition_projections.len(), 1);
        assert_eq!(
            persisted.state.recognition_projections[0]
                .projection
                .projection_id,
            "completed-queue-projection"
        );
        assert_eq!(persisted.state.physical_samples.len(), 2);
        assert_eq!(persisted.state.physical_samples[0].sample, source_sample);
        assert_eq!(persisted.state.physical_samples[1].sample, continued_sample);
        let _ = fs::remove_file(path);
    }
}

#[cfg(all(test, windows))]
mod f4_convert_mock_pipeline_tests {
    use super::*;
    use crate::{
        canvas::{
            CanonicalRasterProjectionSpecV1, PROVISIONAL_DIRECT_SOURCE_API,
            build_canonical_raster_projection_plan, render_canonical_raster,
            transform_canonical_raster_geometry,
        },
        convert::{
            CONVERT_RASTER_HEIGHT_PX, CONVERT_RASTER_SOURCE_PADDING_PX, CONVERT_RASTER_WIDTH_PX,
            LocalConvertProviderV1, prepare_conversion,
        },
        journal::{
            JournalEvent, JournalHeader, JournalReadResult, JournalRecord, JournalStorageLimit,
            MAX_JOURNAL_TEXT_BYTES, MAX_RAW_PAYLOAD_BYTES, MetadataScope, NativeTimestamp,
            PhysicalSample, ProjectionInkBindingV1, ProjectionInputModalityV1,
            ProjectionProviderProvenanceV1, ProjectionStrokeViewV1, RawPosition, RawPressure,
            RecognitionCandidateV1, RecognitionProjectionV1, RegionCorrectionV1,
            SnapshotDisposition, SnapshotReplayResult, StoredRegionCorrection, StrokeRef,
            default_snapshot_path, encode_record_for_capacity_proof, load_with_snapshot,
        },
        project_runtime::{ProjectWriterAck, ProjectWriterHandle},
        provider_protocol::{
            PROVIDER_PROTOCOL_VERSION, ProviderCandidateV1, ProviderCapabilitiesV1,
            ProviderIdentityV1, ProviderInputCapabilityV1, ProviderOutputCapabilityV1,
            RecognitionRequestV1, RecognitionResultV1, WorkerResponseFrameV1,
        },
        win32_pointer::{
            CaptureSource, CoordinateSpace, CoordinateUnits, DirectPenHistoryBatch,
            OwnedPointerSample, PointerAttribution, PointerMessageKind, PressureValidity,
            ProbeRecord, RawPoint, RawScreenPosition,
        },
    };
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        io::{BufRead, BufReader, Read, Write},
        path::PathBuf,
        time::{Duration, Instant},
    };

    struct ReleaseWorkerOnDrop(PathBuf);

    impl Drop for ReleaseWorkerOnDrop {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"release");
        }
    }

    struct SenocrExportTempDirectory(PathBuf);

    impl Drop for SenocrExportTempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn provider_config_path(
        directory: &std::path::Path,
        executable: &std::path::Path,
        arguments: &[String],
    ) -> PathBuf {
        let path = directory.join("f4-convert-provider.json");
        let contents = serde_json::json!({
            "schema_version": 1,
            "providers": [{
                "provider_id": "senocr-v1-fp32-local",
                "executable_path": executable.to_string_lossy(),
                "arguments": arguments,
                "protocol_configuration": {
                    "configuration_id": "f4-convert-synthetic-config",
                    "values": { "fixture": "owned-synthetic-input" }
                },
                "requested_input_modalities": ["raster"],
                "language_hints": ["vi-VN"]
            }]
        });
        fs::write(&path, serde_json::to_vec(&contents).unwrap()).unwrap();
        path
    }

    fn response_frames(request: &RecognitionRequestV1) -> (String, String) {
        let provider = ProviderIdentityV1 {
            provider_id: "senocr-v1-fp32-local".to_owned(),
            provider_version: "synthetic-hosted-mock-v1".to_owned(),
            model_version: None,
            resource_version: None,
        };
        let capabilities = ProviderCapabilitiesV1 {
            inputs: vec![ProviderInputCapabilityV1::Raster],
            outputs: vec![ProviderOutputCapabilityV1::Text],
            languages: request.language_hints.clone(),
        };
        let handshake = WorkerResponseFrameV1::Handshake {
            protocol_version: PROVIDER_PROTOCOL_VERSION,
            provider: provider.clone(),
            configuration_id: request.provider_configuration.configuration_id.clone(),
            configuration_fingerprint: request.provider_configuration_fingerprint.clone(),
            capabilities,
        };
        let recognition = WorkerResponseFrameV1::Recognition {
            protocol_version: PROVIDER_PROTOCOL_VERSION,
            result: RecognitionResultV1 {
                request_id: request.request_id.clone(),
                input_view_id: request.input_view_id.clone(),
                source_revision: request.source_revision.clone(),
                region_id: request.region_id.clone(),
                line_id: request.line_id.clone(),
                provider_configuration_id: request.provider_configuration.configuration_id.clone(),
                provider_configuration_fingerprint: request
                    .provider_configuration_fingerprint
                    .clone(),
                provider,
                provider_provenance: "guarded synthetic Convert fixture; no recognition evidence"
                    .to_owned(),
                consumed_input_modalities: request.requested_input_modalities.clone(),
                candidates: vec![ProviderCandidateV1 {
                    recognized_text: "F4 synthetic conversion result".to_owned(),
                    native_score_raw: None,
                    stroke_ranges: Vec::new(),
                    raw_candidate: serde_json::json!({"fixture":"synthetic-only"}),
                }],
            },
        };
        (
            serde_json::to_string(&handshake).unwrap(),
            serde_json::to_string(&recognition).unwrap(),
        )
    }

    fn execution_for_request(request: &RecognitionRequestV1) -> ProviderExecution {
        let (_, response) = response_frames(request);
        let frame: WorkerResponseFrameV1 = serde_json::from_str(&response).unwrap();
        let WorkerResponseFrameV1::Recognition { result, .. } = frame else {
            panic!("synthetic response fixture must be a recognition frame");
        };
        ProviderExecution {
            provider: result.provider.clone(),
            capabilities: ProviderCapabilitiesV1 {
                inputs: vec![ProviderInputCapabilityV1::Raster],
                outputs: vec![ProviderOutputCapabilityV1::Text],
                languages: request.language_hints.clone(),
            },
            result,
            stderr_bytes: Vec::new(),
            stderr_truncated: false,
            raw_response_transcript: Default::default(),
            process_resources: None,
            timing: crate::provider_protocol::ProviderExecutionTimingV1 {
                process_create_call_to_handshake_ns: 0,
                process_create_call_to_recognition_ns: 0,
                process_create_call_to_parent_exit_ns: 0,
                process_create_call_to_tree_drain_ns: 0,
                model_cold_start_ns: None,
                model_cold_start_unavailable_reason: None,
            },
        }
    }

    fn direct_target(journal_id: &str, session_id: &str, stroke_id: &str) -> StrokeRef {
        StrokeRef {
            journal_id: journal_id.to_owned(),
            session_id: session_id.to_owned(),
            source_api: canvas::PROVISIONAL_DIRECT_SOURCE_API.to_owned(),
            device_id: Some("session-scoped-device-f4".to_owned()),
            pointer_id: Some(17),
            stroke_id: stroke_id.to_owned(),
        }
    }

    fn direct_sample(target: &StrokeRef, source_sequence: u64, x_raw: i64) -> PhysicalSample {
        PhysicalSample {
            session_id: target.session_id.clone(),
            source_api: target.source_api.clone(),
            source_device_id: target.device_id.clone(),
            pointer_id: target.pointer_id,
            stroke_id: Some(target.stroke_id.clone()),
            source_sequence,
            config_id: Some("f4-synthetic-config".to_owned()),
            app_arrival_elapsed_ns: u128::from(source_sequence),
            position: Some(RawPosition {
                coordinate_space: "windows-screen-coordinates".to_owned(),
                units: "screen-pixel".to_owned(),
                x_raw,
                y_raw: 160,
            }),
            pressure: None,
            native_timestamp: None,
            contact_range_state: Some("contact".to_owned()),
            button_state_raw: None,
            tilt_x_raw: None,
            tilt_y_raw: None,
            rotation_raw: None,
            raw_payload: vec![0xFA, u8::try_from(source_sequence).unwrap_or_default()],
        }
    }

    fn direct_ui_batch(
        message_sequence: u64,
        message_kind: PointerMessageKind,
        x_screen_px: i32,
        y_screen_px: i32,
    ) -> DirectPenHistoryBatch {
        let pointer_id = 29;
        let device_handle = 0xD129;
        DirectPenHistoryBatch {
            source: CaptureSource::DirectWmPointerPenHistory,
            message_sequence,
            message_id_raw: 0,
            message_hwnd_raw_session_scoped: 0xBEEF,
            message_time_ms_raw: Some(u32::try_from(message_sequence).unwrap_or_default()),
            message_kind,
            pointer_id_requested: pointer_id,
            hook_observed_elapsed_ns: u128::from(message_sequence),
            hook_qpc_count_raw: Some(message_sequence),
            hook_qpc_issue: None,
            qpc_frequency_hz: Some(10_000_000),
            native_history_count: 1,
            samples: vec![OwnedPointerSample {
                history_index_newest_first: 0,
                chronological_index: 0,
                attribution: PointerAttribution::MatchesRequestedPointer,
                pointer_type_raw: windows_sys::Win32::UI::WindowsAndMessaging::PT_PEN,
                pointer_id_raw: pointer_id,
                frame_id_raw: u32::try_from(message_sequence).unwrap_or_default(),
                source_device_handle_raw_session_scoped: device_handle,
                target_hwnd_raw_session_scoped: 0xBEEF,
                pointer_flags_raw: 0,
                button_change_type_raw: 0,
                position: RawScreenPosition {
                    coordinate_space: CoordinateSpace::WindowsScreenCoordinates,
                    pixel_units: CoordinateUnits::ScreenPixel,
                    pt_pixel_location_raw: RawPoint {
                        x: x_screen_px,
                        y: y_screen_px,
                    },
                    himetric_units: CoordinateUnits::HimetricHundredthMillimeter,
                    pt_himetric_location_raw: RawPoint { x: 0, y: 0 },
                },
                performance_count_qpc_raw: message_sequence,
                dw_time_ms_wrapping_raw: u32::try_from(message_sequence).unwrap_or_default(),
                history_count_raw: 1,
                input_data_raw: 0,
                key_states_raw: 0,
                pen_flags_raw: 0,
                pen_mask_raw: 0,
                pressure_raw: 0,
                pressure_validity: PressureValidity::NotReported,
                rotation_raw: 0,
                tilt_x_raw: 0,
                tilt_y_raw: 0,
                tilt: None,
                validation_issues: Vec::new(),
            }],
        }
    }

    fn focused_modal_callback_record() -> ProbeRecord {
        ProbeRecord::Lifecycle(LifecycleEventRecord {
            source: CaptureSource::PublicWinitWindowEvent,
            kind: LifecycleEventKind::WindowFocusLost,
            app_observed_elapsed_ns: 22,
            message_id_raw: None,
            message_hwnd_raw_session_scoped: None,
            wparam_raw: None,
            lparam_raw: None,
            native_message_time_ms_raw: None,
            pointer_id_raw: None,
            winit_device_id_debug: None,
            event_loop_wait_start_elapsed_ns: None,
            event_loop_requested_resume_elapsed_ns: None,
            event_loop_wake_lateness_ns: None,
            controlled_stall_duration_ns: None,
            issue_debug: None,
        })
    }

    #[test]
    fn modal_cancel_quarantines_pointer_and_focus_rows_but_keeps_pre_and_next_stroke_ordered() {
        let mut state = ProbeState::default();
        let pre_modal = direct_ui_batch(1, PointerMessageKind::Update, 10, 20);
        state.record(ProbeRecord::DirectPenHistory(pre_modal.clone()));
        let mut cursor = PendingRecordCursor::default();
        assert_eq!(cursor.take_new_range(1), 0..1);

        let mut dialog_open = false;
        let (cancelled, fence) = with_owned_modal_flag(&mut dialog_open, || {
            state.begin_modal_observation().unwrap();
            for (sequence, kind) in [
                (10, PointerMessageKind::Down),
                (11, PointerMessageKind::Update),
                (12, PointerMessageKind::Up),
            ] {
                state.record(ProbeRecord::DirectPenHistory(direct_ui_batch(
                    sequence, kind, 30, 40,
                )));
            }
            state.record(focused_modal_callback_record());
            (None::<()>, state.end_modal_observation().unwrap())
        })
        .unwrap();
        assert_eq!(cancelled, None);
        assert!(!dialog_open);
        assert!(modal_probe_fence_is_owned(&state, &fence));
        let mut owners = DirectUiPointerOwnerTracker::default();
        assert!(owners.reconcile_modal_pointer_ids(&[], &[29]));

        assert_eq!(state.pending_records().len(), 5);
        let ProbeRecord::DirectPenHistory(retained_pre_modal) = &state.pending_records()[0] else {
            panic!("the pre-modal tail must remain retained");
        };
        assert_eq!(retained_pre_modal, &pre_modal);
        let modal_range = cursor.take_new_range(state.pending_records().len());
        for index in modal_range {
            assert!(state.pending_record_is_modal_owned(index));
        }

        let fresh = [
            direct_ui_batch(30, PointerMessageKind::Down, 50, 60),
            direct_ui_batch(31, PointerMessageKind::Update, 51, 61),
            direct_ui_batch(32, PointerMessageKind::Up, 52, 62),
        ];
        for batch in fresh {
            state.record(ProbeRecord::DirectPenHistory(batch));
        }
        let new_range = cursor.take_new_range(state.pending_records().len());
        let mut captured_sequences = Vec::new();
        for record in &state.pending_records()[new_range] {
            let ProbeRecord::DirectPenHistory(batch) = record else {
                panic!("only the fresh direct stroke is in the capture range");
            };
            let route = route_direct_batch_to_correction_ui(&mut owners, batch, None, None, None);
            assert_eq!(route.0, DirectUiPointerRoute::Canvas);
            captured_sequences.push(batch.message_sequence);
        }
        assert_eq!(captured_sequences, vec![30_u64, 31, 32]);
        assert!(
            cursor
                .take_new_range(state.pending_records().len())
                .is_empty()
        );
    }

    #[test]
    fn modal_down_contact_keeps_its_post_return_up_out_of_capture() {
        let mut state = ProbeState::default();
        state.begin_modal_observation().unwrap();
        state.record(ProbeRecord::DirectPenHistory(direct_ui_batch(
            10,
            PointerMessageKind::Down,
            30,
            40,
        )));
        let fence = state.end_modal_observation().unwrap();
        assert!(modal_probe_fence_is_owned(&state, &fence));

        let mut cursor = PendingRecordCursor::default();
        let mut owners = DirectUiPointerOwnerTracker::default();
        assert!(owners.reconcile_modal_pointer_ids(&[29], &[29]));
        let modal_range = cursor.take_new_range(state.pending_records().len());
        assert!(state.pending_record_is_modal_owned(modal_range.start));
        state.record(ProbeRecord::DirectPenHistory(direct_ui_batch(
            11,
            PointerMessageKind::Up,
            30,
            40,
        )));
        let up_range = cursor.take_new_range(state.pending_records().len());
        let ProbeRecord::DirectPenHistory(up) = &state.pending_records()[up_range.start] else {
            panic!("the first post-modal record is the native Up");
        };
        assert!(owners.reconcile_modal_pointer_ids(&[], &[29]));
        assert_eq!(
            route_direct_batch_to_correction_ui(&mut owners, up, None, None, None).0,
            DirectUiPointerRoute::ModalOwned
        );

        state.record(ProbeRecord::DirectPenHistory(direct_ui_batch(
            12,
            PointerMessageKind::Down,
            31,
            41,
        )));
        let fresh_down_range = cursor.take_new_range(state.pending_records().len());
        let ProbeRecord::DirectPenHistory(fresh_down) =
            &state.pending_records()[fresh_down_range.start]
        else {
            panic!("the next native Down is a fresh contact");
        };
        assert!(owners.reconcile_modal_pointer_ids(&[], &[]));
        assert_eq!(
            route_direct_batch_to_correction_ui(&mut owners, fresh_down, None, None, None,).0,
            DirectUiPointerRoute::Canvas
        );
    }

    fn provider_for_expected_request(
        directory: &std::path::Path,
        executable: &std::path::Path,
        state: &journal::JournalReplayState,
        target: &StrokeRef,
        active_session_id: &str,
        generation: u64,
    ) -> (
        PathBuf,
        LocalConvertProviderV1,
        convert::PreparedConversionV1,
    ) {
        let config_path = provider_config_path(directory, executable, &[]);
        let provider = LocalConvertProviderV1::load(&config_path, None).unwrap();
        let request_id = format!("convert-{active_session_id}-{generation}");
        let cancellation = AtomicBool::new(false);
        let prepared = prepare_conversion(
            state,
            std::slice::from_ref(target),
            &request_id,
            "line-1",
            &provider,
            &cancellation,
        )
        .unwrap();
        (config_path, provider, prepared)
    }

    fn make_test_app(
        project_path: PathBuf,
        project_journal_id: String,
        active_session_id: String,
        writer: ProjectWriterHandle,
        provider: Option<LocalConvertProviderV1>,
        scene: CanvasScene,
        app_clock_origin: Instant,
    ) -> ProbeApp {
        let mut probe = ProbeState::default();
        probe.set_capture_mode(CaptureMode::DirectWmPointer);
        let probe_state = Rc::new(RefCell::new(probe));
        let wintab_capture = {
            let mut state = probe_state.borrow_mut();
            WintabCapture::new(CaptureMode::DirectWmPointer, app_clock_origin, &mut state)
        };
        ProbeApp {
            window: None,
            focused: None,
            client_size: None,
            last_title: None,
            last_title_update: None,
            startup_error: None,
            capture_mode: CaptureMode::DirectWmPointer,
            app_clock_origin,
            probe_state,
            wintab: Rc::new(RefCell::new(wintab_capture)),
            wintab_control_observer: None,
            wintab_control_pending: Arc::new(AtomicBool::new(false)),
            session_writer: None,
            session_path: Some(project_path.with_extension("session.tsv")),
            session_writer_failed: false,
            diagnostics_status: None,
            project_writer: Some(writer),
            read_only_project: None,
            project_path,
            project_journal_id,
            local_convert_provider: provider,
            provider_worker: None,
            pending_convert: None,
            #[cfg(test)]
            last_provider_error_code: None,
            #[cfg(test)]
            injected_modal_observer_poison: false,
            #[cfg(test)]
            poisoned_close_choice_override: None,
            #[cfg(test)]
            project_capacity_close_choice_override: None,
            #[cfg(test)]
            project_window_launch_override: None,
            read_only_gui_observed: None,
            correction_session: None,
            pending_correction: None,
            pending_export: None,
            export_formats: export::ExportFormats::DEFAULT,
            next_correction_id: 1,
            correction_focus: CorrectionPaneFocus::None,
            correction_panel_status: String::new(),
            provider_config_path_editor: CorrectionTextEditor::new("").unwrap(),
            provider_id_editor: CorrectionTextEditor::new("").unwrap(),
            export_path_editor: CorrectionTextEditor::new("").unwrap(),
            direct_ui_pointer_owners: DirectUiPointerOwnerTracker::default(),
            deferred_pane_actions: Vec::new(),
            correction_pane_scroll: CorrectionPaneScrollOffsets::default(),
            pane_text_measurements: GdiTextAdvanceCache::default(),
            correction_editor_browse_mode: false,
            correction_mouse_selection_anchor: None,
            correction_mouse_selecting: false,
            alt_graph_active: false,
            next_convert_generation: 1,
            project_generation: 1,
            convert_view_generation: 0,
            active_session_id,
            active_config_id: "f4-synthetic-config".to_owned(),
            direct_input_tracker: CanvasInputTracker::default(),
            canvas_tool_gesture_tracker: CanvasToolGestureTracker::default(),
            deferred_canvas_intents: Vec::new(),
            last_project_message_sequence: 0,
            pending_record_cursor: PendingRecordCursor::default(),
            next_project_batch_id: 1,
            deferred_capture_batch: None,
            unwritten_capture_batches: Vec::new(),
            project_capacity_recovery: None,
            project_incomplete_reason: None,
            project_recovery_note: None,
            historical_interrupted_strokes_at_start: 0,
            controlled_stall: ControlledStallTrigger::default(),
            canvas_scene: scene,
            canvas_viewport: CanvasViewport::default(),
            canvas_origin: None,
            canvas_dpi_scale_factor: 1.0,
            canvas_cursor_client: None,
            canvas_modifiers: ModifiersState::empty(),
            canvas_selection_drag_start: None,
            canvas_move_drag_start: None,
            canvas_pan_drag_last: None,
            canvas_status: "synthetic F4 controller test".to_owned(),
            close_state: CloseState::Open,
            close_after_correction_ack: false,
            project_finish_result: None,
            owned_dialog_open: false,
            modal_native_observer: None,
            pending_close_choice_resolution: None,
            poisoned_close_prompt_pending: false,
            poisoned_close_recovery_active: false,
            project_writer_stopped_with_deferred_batch: false,
            deferred_owned_modal_request: None,
        }
    }

    fn wait_for_poisoned_close_raw_capture(app: &mut ProbeApp) -> Vec<JournalRecord> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let acknowledgements = app
                .project_writer
                .as_mut()
                .expect("the recovery fixture retains its project writer")
                .drain_acks();
            for acknowledgement in acknowledgements {
                match acknowledgement {
                    ProjectWriterAck::CaptureCommitted {
                        batch_id: 1,
                        records,
                    } => {
                        return records;
                    }
                    ProjectWriterAck::CaptureFailed {
                        batch_id: 1, error, ..
                    } => {
                        panic!("fixed raw recovery event failed to persist: {error}");
                    }
                    _ => {}
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the fixed raw recovery event was not acknowledged"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn poisoned_close_recovery_app(
        choice: project_dialog::CloseChoice,
    ) -> (ProbeApp, SenocrExportTempDirectory) {
        let directory = std::env::temp_dir().join(format!(
            "lassoink-poisoned-close-recovery-{}-{}",
            process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let cleanup = SenocrExportTempDirectory(directory.clone());
        let project_path = directory.join("poisoned-close-recovery.inkj");
        let journal_id = "poisoned-close-recovery-project";
        let session_id = PANE_SCROLL_SESSION_ID;
        let (session, _, saved_text, _) = scroll_state_correction_session(journal_id);
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        let correction_target = direct_target(
            journal_id,
            PANE_SCROLL_SESSION_ID,
            "pane-scroll-correction-source",
        );
        journal_writer
            .start_stroke(correction_target.clone(), StrokeViewFrame::default(), 1)
            .unwrap();
        journal_writer
            .append_sample(direct_sample(&correction_target, 1, 123))
            .unwrap();
        journal_writer.commit_stroke(correction_target, 2).unwrap();
        journal_writer
            .append_recognition_projection_record(session.projection().clone(), 3)
            .unwrap();
        journal_writer
            .append_region_correction_record(
                RegionCorrectionV1 {
                    correction_id: "pane-scroll-saved-correction".to_owned(),
                    projection_id: session.projection().projection_id.clone(),
                    ink: session.projection().ink.clone(),
                    action: RegionCorrectionActionV1::SetText(saved_text),
                },
                4,
            )
            .unwrap();
        let writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let mut app = make_test_app(
            project_path,
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            None,
            CanvasScene::default(),
            Instant::now(),
        );
        app.correction_session = Some(session);
        app.injected_modal_observer_poison = true;
        app.poisoned_close_choice_override = Some(choice);
        let raw_target = direct_target(journal_id, &app.active_session_id, "poisoned-close-raw");
        app.deferred_capture_batch = Some((
            1,
            39,
            vec![
                DirectCaptureEvent::StrokeStarted {
                    target: raw_target.clone(),
                    view_frame: StrokeViewFrame {
                        screen_origin_x_px: 0,
                        screen_origin_y_px: 0,
                        dpi_scale_factor_bits: 1.0_f64.to_bits(),
                        canvas_zoom_bits: 1.0_f64.to_bits(),
                        canvas_pan_x_bits: 0.0_f64.to_bits(),
                        canvas_pan_y_bits: 0.0_f64.to_bits(),
                        toolbar_height_px: 0,
                    },
                    app_arrival_elapsed_ns: 1,
                },
                DirectCaptureEvent::PhysicalSample(Box::new(direct_sample(&raw_target, 1, 123))),
            ],
        ));
        app.next_project_batch_id = 2;
        (app, cleanup)
    }

    const PANE_SCROLL_SESSION_ID: &str = "pane-scroll-session";

    fn scroll_state_correction_session(
        journal_id: &str,
    ) -> (CorrectionSession, String, String, String) {
        let projection_id = "pane-scroll-projection";
        let provider_text = format!("PROVIDER-HEAD-{}-PROVIDER-TAIL", "p".repeat(220));
        let saved_text = format!("SAVED-ORIGINAL-HEAD-{}-SAVED-TAIL", "s".repeat(64));
        let draft_text = format!("DIRTY-DRAFT-HEAD-{}-DIRTY-DRAFT-TAIL", "d".repeat(260));
        let target = direct_target(
            journal_id,
            PANE_SCROLL_SESSION_ID,
            "pane-scroll-correction-source",
        );
        let ink = ProjectionInkBindingV1 {
            journal_id: journal_id.to_owned(),
            logical_revision: 1,
            last_sequence: 3,
            region_id: "pane-scroll-region".to_owned(),
            line_id: Some("pane-scroll-line".to_owned()),
            input_view_id: "input-view-v1-0000000000000001".to_owned(),
            ink_binding_sha256: "a".repeat(64),
            selected_strokes: vec![target.clone()],
            source_sample_sequences: vec![2],
            stroke_views: vec![ProjectionStrokeViewV1 {
                stroke: target,
                frame: StrokeViewFrame::default(),
            }],
        };
        let projection = RecognitionProjectionV1 {
            projection_id: projection_id.to_owned(),
            ink: ink.clone(),
            provider: ProjectionProviderProvenanceV1 {
                provider_id: "pane-scroll-provider".to_owned(),
                provider_version: "synthetic-v1".to_owned(),
                model_version: Some("model-scroll-v1".to_owned()),
                resource_version: Some("resource-scroll-v1".to_owned()),
                configuration_id: "pane-scroll-config".to_owned(),
                configuration_fingerprint: "provider-config-v1-fnv64-0000000000000001".to_owned(),
            },
            candidates: vec![RecognitionCandidateV1 {
                rank: 0,
                recognized_text: provider_text.clone(),
                native_score_raw: Some("0.875".to_owned()),
                stroke_ranges: Vec::new(),
            }],
            input_modalities: None,
            generated_raster: None,
        };
        let saved_correction = RegionCorrectionV1 {
            correction_id: "pane-scroll-saved-correction".to_owned(),
            projection_id: projection_id.to_owned(),
            ink,
            action: RegionCorrectionActionV1::SetText(saved_text.clone()),
        };
        let mut state = JournalReplayState::default();
        state.journal_id = journal_id.to_owned();
        state.current_session_id = PANE_SCROLL_SESSION_ID.to_owned();
        state.last_sequence = 5;
        state.logical_revision = 1;
        state
            .recognition_projections
            .push(StoredRecognitionProjection {
                sequence: 4,
                app_epoch_id: PANE_SCROLL_SESSION_ID.to_owned(),
                app_arrival_elapsed_ns: 3,
                projection,
            });
        state.region_corrections.push(StoredRegionCorrection {
            sequence: 5,
            app_epoch_id: PANE_SCROLL_SESSION_ID.to_owned(),
            app_arrival_elapsed_ns: 4,
            correction: saved_correction,
        });
        let mut session = CorrectionSession::open(&state, projection_id).unwrap();
        session.set_text(&draft_text).unwrap();
        session.select_graphemes(5, 21);
        (session, provider_text, saved_text, draft_text)
    }

    #[test]
    fn injected_poison_close_recovery_keeps_raw_rows_and_choice_semantics() {
        for choice in [
            project_dialog::CloseChoice::Cancel,
            project_dialog::CloseChoice::Save,
            project_dialog::CloseChoice::Discard,
        ] {
            let (mut app, cleanup) = poisoned_close_recovery_app(choice);
            let project_path = app.project_path.clone();
            let raw_target = direct_target(
                &app.project_journal_id,
                &app.active_session_id,
                "poisoned-close-raw",
            );
            let draft_before = app
                .correction_session
                .as_ref()
                .expect("fixed correction fixture is present")
                .text()
                .to_owned();
            assert!(app.correction_session.as_ref().unwrap().is_dirty());

            app.request_close();

            assert!(app.project_incomplete_reason.is_some());
            if choice == project_dialog::CloseChoice::Discard {
                assert_eq!(
                    app.canvas_status,
                    "Closing after confirmed save/discard; durable project writes are draining."
                );
            } else {
                assert!(app.canvas_status.starts_with("CAPTURE INCOMPLETE:"));
            }
            assert!(app.modal_native_observer.is_none());
            assert!(!app.owned_dialog_open);
            assert!(app.deferred_capture_batch.is_none());
            match choice {
                project_dialog::CloseChoice::Cancel => {
                    assert_eq!(app.close_state, CloseState::Open);
                    assert!(!app.poisoned_close_recovery_active);
                    assert!(app.pending_correction.is_none());
                    let session = app.correction_session.as_ref().unwrap();
                    assert!(session.is_dirty());
                    assert_eq!(session.text(), draft_before);
                }
                project_dialog::CloseChoice::Save => {
                    assert_eq!(app.close_state, CloseState::AwaitingCorrectionSave);
                    assert!(app.poisoned_close_recovery_active);
                    assert!(app.close_after_correction_ack);
                    assert!(app.pending_correction.is_some());
                    let session = app.correction_session.as_ref().unwrap();
                    assert!(session.is_dirty());
                    assert_eq!(session.text(), draft_before);
                }
                project_dialog::CloseChoice::Discard => {
                    assert_eq!(app.close_state, CloseState::Draining);
                    assert!(app.poisoned_close_recovery_active);
                    assert!(app.pending_correction.is_none());
                    let session = app.correction_session.as_ref().unwrap();
                    assert!(!session.is_dirty());
                    assert!(session.is_cancelled());
                }
            }

            let capture_records = wait_for_poisoned_close_raw_capture(&mut app);
            assert_eq!(capture_records.len(), 2);
            let incomplete_reason = app.project_incomplete_reason.clone();
            let writer = app.project_writer.take().unwrap();
            writer.finish(100, incomplete_reason).unwrap();
            let persisted = read_journal(&project_path).unwrap();
            assert_eq!(persisted.state.stroke_starts.len(), 2);
            assert_eq!(persisted.state.physical_samples.len(), 2);
            assert!(persisted.state.active_strokes.is_empty());
            assert!(
                persisted
                    .state
                    .stroke_interruptions
                    .iter()
                    .any(|interruption| {
                        interruption.target == raw_target
                            && interruption.reason
                                == crate::journal::StrokeInterruptionReason::ProcessEndedWithoutPenUp
                    })
            );
            if choice == project_dialog::CloseChoice::Save {
                assert_eq!(persisted.state.region_corrections.len(), 2);
            } else {
                assert_eq!(persisted.state.region_corrections.len(), 1);
            }
            drop(app);
            drop(cleanup);
        }
    }

    #[test]
    fn pane_wheel_preserves_dirty_session_candidates_and_convert_intent() {
        let directory = std::env::temp_dir().join(format!(
            "lassoink-pane-scroll-state-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let project_path = directory.join("pane-scroll-state.inkj");
        let journal_id = "pane-scroll-state-project";
        let session_id = "pane-scroll-state-session";
        let journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("pane-scroll-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        let writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let config_path = provider_config_path(&directory, &std::env::current_exe().unwrap(), &[]);
        let provider = LocalConvertProviderV1::load(&config_path, None).unwrap();
        let mut app = make_test_app(
            project_path,
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            Some(provider),
            CanvasScene::default(),
            Instant::now(),
        );
        app.client_size = Some((960, 720));
        app.correction_focus = CorrectionPaneFocus::CorrectionEditor;
        let (session, provider_text, saved_text, draft_text) =
            scroll_state_correction_session(journal_id);
        app.correction_session = Some(session);
        app.convert_view_generation = 41;
        app.pending_convert = Some(PendingConvert {
            generation: 7,
            project_generation: app.project_generation,
            view_generation: app.convert_view_generation,
            cancelled: false,
            selected_strokes_in_ui_order: Vec::new(),
            line_id: "pane-scroll-line".to_owned(),
            request: None,
            ink_binding: None,
            generated_raster: None,
            phase: PendingConvertPhase::SnapshotForPreparation { batch_id: 77 },
        });

        let viewport_before = app.canvas_viewport;
        let view_generation_before = app.convert_view_generation;
        let session = app.correction_session.as_ref().unwrap();
        let candidate_before = session.projection().candidates[0].recognized_text.clone();
        let effective_before = session.effective_text().map(str::to_owned);
        let history_before = session.correction_history().to_vec();
        let latest_saved_before = session.latest_saved_action().cloned();
        let draft_action_before = session.draft_action();
        let selected_text_before = session.selected_text().map(str::to_owned);
        let selection_before = session.editor().selection_graphemes();
        let cursor_before = session.editor().cursor_grapheme();
        let undo_depth_before = session.editor().undo_depth();
        assert!(session.is_dirty());
        assert_eq!(candidate_before, provider_text);
        assert_eq!(
            latest_saved_before,
            Some(RegionCorrectionActionV1::SetText(saved_text))
        );
        assert_eq!(session.text(), draft_text);
        let pending_batch_before = 77_u64;

        for section in [
            CorrectionPaneTextSection::ProviderOutput,
            CorrectionPaneTextSection::EffectiveText,
            CorrectionPaneTextSection::Draft,
        ] {
            let layout = app.correction_pane_layout().unwrap();
            let region = layout
                .scroll_regions
                .iter()
                .find(|region| region.section == section)
                .unwrap();
            assert!(region.total_rows > region.visible_rows);
            let row = region.row_range.start;
            let offset_before = app.correction_pane_scroll.get(section);
            app.canvas_cursor_client = Some((
                f64::from(960 - CORRECTION_PANE_WIDTH_PX + CORRECTION_PANE_PADDING_PX + 1),
                f64::from(
                    CORRECTION_PANE_PADDING_PX
                        + i32::try_from(row).unwrap() * CORRECTION_PANE_ROW_HEIGHT_PX
                        + 1,
                ),
            ));
            assert!(app.handle_correction_pane_wheel(&MouseScrollDelta::LineDelta(0.0, -1.0)));
            assert_eq!(app.correction_pane_scroll.get(section), offset_before + 1);

            let session = app.correction_session.as_ref().unwrap();
            assert_eq!(
                session.projection().candidates[0].recognized_text,
                candidate_before
            );
            assert_eq!(
                session.effective_text().map(str::to_owned),
                effective_before
            );
            assert_eq!(session.text(), draft_text);
            assert_eq!(session.draft_action(), draft_action_before);
            assert_eq!(session.correction_history(), history_before.as_slice());
            assert_eq!(session.latest_saved_action(), latest_saved_before.as_ref());
            assert_eq!(
                session.selected_text().map(str::to_owned),
                selected_text_before
            );
            assert_eq!(session.editor().selection_graphemes(), selection_before);
            assert_eq!(session.editor().cursor_grapheme(), cursor_before);
            assert_eq!(session.editor().undo_depth(), undo_depth_before);
            assert!(matches!(
                app.pending_convert.as_ref(),
                Some(PendingConvert {
                    generation: 7,
                    cancelled: false,
                    phase: PendingConvertPhase::SnapshotForPreparation { batch_id },
                    ..
                }) if *batch_id == pending_batch_before
            ));
            assert_eq!(app.canvas_viewport.zoom(), viewport_before.zoom());
            assert_eq!(app.canvas_viewport.pan(), viewport_before.pan());
            assert_eq!(app.convert_view_generation, view_generation_before);
        }

        app.finish_project_writer().unwrap();
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    #[ignore = "guarded hosted Windows Convert intent retry and writer ordering fixture"]
    fn queued_convert_intent_retries_snapshot_after_accepted_raw_rows() {
        require_native_ui_test_opt_in();
        let directory = std::env::temp_dir().join(format!(
            "lassoink-convert-intent-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let project_path = directory.join("convert-intent.inkj");
        let journal_id = "convert-intent-project";
        let active_session_id = "convert-intent-session";
        let target = direct_target(journal_id, active_session_id, "selected-stroke");
        let frame = StrokeViewFrame::default();
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: active_session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target.clone(), frame, 1)
            .unwrap();
        journal_writer
            .append_sample(direct_sample(&target, 1, 120))
            .unwrap();
        journal_writer.commit_stroke(target.clone(), 2).unwrap();
        let initial_state = journal_writer.replay_state().clone();
        let mut scene =
            CanvasScene::from_journal(&initial_state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target.clone())).unwrap();
        let project_writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let config_path = provider_config_path(&directory, &std::env::current_exe().unwrap(), &[]);
        let provider = LocalConvertProviderV1::load(&config_path, None).unwrap();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            active_session_id.to_owned(),
            project_writer,
            Some(provider),
            scene,
            Instant::now(),
        );

        let mut unowned_sample = direct_sample(&target, 2, 240);
        unowned_sample.stroke_id = None;
        app.project_writer
            .as_mut()
            .unwrap()
            .try_capture_batch(
                1,
                vec![DirectCaptureEvent::PhysicalSample(Box::new(
                    unowned_sample.clone(),
                ))],
            )
            .unwrap();
        for batch_id in 2..=8 {
            app.project_writer
                .as_mut()
                .unwrap()
                .try_snapshot_for_convert(batch_id)
                .unwrap();
        }
        app.next_project_batch_id = 9;
        app.start_or_cancel_convert();
        assert!(matches!(
            app.pending_convert.as_ref(),
            Some(PendingConvert {
                phase: PendingConvertPhase::QueueSnapshotForPreparation { batch_id: 9 },
                ..
            })
        ));
        assert!(app.canvas_status.contains("intent retained"));

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut initial_acks = Vec::new();
        while !app.project_writer.as_ref().unwrap().is_idle() {
            initial_acks.extend(app.project_writer.as_mut().unwrap().drain_acks());
            assert!(
                Instant::now() < deadline,
                "writer queue did not drain for Convert retry"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        initial_acks.extend(app.project_writer.as_mut().unwrap().drain_acks());
        assert!(matches!(
            initial_acks.first(),
            Some(ProjectWriterAck::CaptureCommitted { records, .. })
                if records.len() == 1
                    && matches!(&records[0].event,
                        JournalEvent::PhysicalSample(sample) if sample.stroke_id.is_none())
        ));

        app.poll_convert();
        assert!(matches!(
            app.pending_convert.as_ref(),
            Some(PendingConvert {
                phase: PendingConvertPhase::SnapshotForPreparation { batch_id: 9 },
                ..
            })
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut retried_snapshot = None;
        while retried_snapshot.is_none() {
            for ack in app.project_writer.as_mut().unwrap().drain_acks() {
                if let ProjectWriterAck::ConvertSnapshot { batch_id: 9, state } = ack {
                    retried_snapshot = Some(*state);
                }
            }
            assert!(
                Instant::now() < deadline,
                "retained Convert snapshot did not ACK"
            );
            if retried_snapshot.is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let frozen_state = retried_snapshot.unwrap();
        assert_eq!(frozen_state.physical_samples.len(), 2);
        assert_eq!(frozen_state.physical_samples[1].sample, unowned_sample);
        assert!(frozen_state.physical_samples[1].sample.stroke_id.is_none());
        assert_eq!(frozen_state.stroke_starts.len(), 1);

        app.cancel_convert("test cleanup".to_owned());
        app.finish_project_writer().unwrap();
        let persisted = read_journal(&project_path).unwrap();
        assert_eq!(persisted.state.physical_samples.len(), 2);
        assert_eq!(persisted.state.physical_samples[1].sample, unowned_sample);
        assert_eq!(persisted.state.stroke_starts.len(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "guarded hosted Windows Direct-pointer pane action and writer ordering fixture"]
    fn direct_pen_convert_click_queues_raw_rows_before_one_snapshot_and_suppresses_mouse_promotion()
    {
        require_native_ui_test_opt_in();
        let directory = std::env::temp_dir().join(format!(
            "lassoink-direct-pane-action-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let project_path = directory.join("direct-pane-action.inkj");
        let journal_id = "direct-pane-action-project";
        let session_id = "direct-pane-action-session";
        let target = direct_target(journal_id, session_id, "committed-selection");
        let frame = StrokeViewFrame::default();
        let initial_sample = direct_sample(&target, 1, 40);
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target.clone(), frame, 1)
            .unwrap();
        journal_writer.append_sample(initial_sample).unwrap();
        journal_writer.commit_stroke(target.clone(), 2).unwrap();
        let initial_state = journal_writer.replay_state().clone();
        let mut scene =
            CanvasScene::from_journal(&initial_state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target)).unwrap();
        let writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let config_path = provider_config_path(&directory, &std::env::current_exe().unwrap(), &[]);
        let provider = LocalConvertProviderV1::load(&config_path, None).unwrap();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            Some(provider),
            scene,
            Instant::now(),
        );
        // Setup/config parsing is explicit and does not start the worker.
        assert!(config_path.is_file());
        app.canvas_origin = Some(CanvasOrigin::default());
        app.client_size = Some((960, 720));

        let layout = app.correction_pane_layout().unwrap();
        let pdf_target = layout
            .format_hit_targets
            .iter()
            .find(|(_, action)| *action == CorrectionPaneAction::TogglePdf)
            .map(|(range, _)| range.clone())
            .unwrap();
        let format_row = layout.format_row.unwrap();
        let format_click_x = 600 + CORRECTION_PANE_PADDING_PX + pdf_target.start + 1;
        let format_click_y = CORRECTION_PANE_PADDING_PX
            + i32::try_from(format_row).unwrap() * CORRECTION_PANE_ROW_HEIGHT_PX
            + 2;
        app.canvas_cursor_client = Some((f64::from(format_click_x), f64::from(format_click_y)));
        assert!(app.handle_correction_mouse_button(MouseButton::Left, ElementState::Pressed));
        assert!(app.export_formats.pdf);
        let layout = app.correction_pane_layout().unwrap();
        let action_row = layout.action_row.unwrap();
        let click_x = 600 + CORRECTION_PANE_PADDING_PX + 16;
        let click_y = CORRECTION_PANE_PADDING_PX
            + i32::try_from(action_row).unwrap() * CORRECTION_PANE_ROW_HEIGHT_PX
            + 2;
        let down = direct_ui_batch(1, PointerMessageKind::Down, click_x, click_y);
        let up = direct_ui_batch(2, PointerMessageKind::Up, click_x, click_y);
        app.probe_state
            .borrow_mut()
            .record(ProbeRecord::DirectPenHistory(down));
        app.probe_state
            .borrow_mut()
            .record(ProbeRecord::DirectPenHistory(up));

        let before_visible_strokes = app
            .canvas_scene
            .render_plan(app.canvas_viewport)
            .unwrap()
            .len();
        app.process_pending_project_capture();
        assert_eq!(before_visible_strokes, 1);
        assert_eq!(
            app.canvas_scene
                .render_plan(app.canvas_viewport)
                .unwrap()
                .len(),
            before_visible_strokes,
            "pane-started Direct gesture must not add visible ink"
        );
        assert!(matches!(
            app.pending_convert.as_ref(),
            Some(PendingConvert {
                generation: 1,
                phase: PendingConvertPhase::SnapshotForPreparation { batch_id: 2 },
                ..
            })
        ));
        assert!(
            !app.project_writer.as_ref().unwrap().is_idle(),
            "capture and snapshot ACKs should still be pending"
        );

        app.correction_panel_status = format!(
            "SCROLL-HEAD-{}-SCROLL-MIDDLE-{}-SCROLL-TAIL",
            "s".repeat(60),
            "t".repeat(60),
        );
        let pane_before_scroll = app.correction_pane_layout().unwrap();
        assert!(correction_pane_visible_row_count(720) >= pane_before_scroll.lines.len());
        let action_row_before_scroll = pane_before_scroll.action_row;
        let provider_path_row_before_scroll = pane_before_scroll.provider_path_row;
        let provider_id_row_before_scroll = pane_before_scroll.provider_id_row;
        let load_row_before_scroll = pane_before_scroll.load_config_row;
        let export_row_before_scroll = pane_before_scroll.export_path_row;
        let status_region = pane_before_scroll
            .scroll_regions
            .iter()
            .find(|region| region.section == CorrectionPaneTextSection::Status)
            .unwrap();
        assert!(status_region.total_rows > status_region.visible_rows);
        let scroll_offset_before = app
            .correction_pane_scroll
            .get(CorrectionPaneTextSection::Status);
        let viewport_before_scroll = app.canvas_viewport;
        let generation_before_scroll = app.convert_view_generation;
        app.canvas_cursor_client = Some((
            f64::from(960 - CORRECTION_PANE_WIDTH_PX + CORRECTION_PANE_PADDING_PX + 1),
            f64::from(
                CORRECTION_PANE_PADDING_PX
                    + i32::try_from(status_region.row_range.start).unwrap()
                        * CORRECTION_PANE_ROW_HEIGHT_PX
                    + 1,
            ),
        ));
        assert!(app.handle_correction_pane_wheel(&MouseScrollDelta::LineDelta(0.0, -1.0)));
        assert!(
            app.correction_pane_scroll
                .get(CorrectionPaneTextSection::Status)
                > scroll_offset_before
        );
        assert_eq!(app.canvas_viewport.zoom(), viewport_before_scroll.zoom());
        assert_eq!(app.canvas_viewport.pan(), viewport_before_scroll.pan());
        assert_eq!(app.convert_view_generation, generation_before_scroll);
        let pane_after_scroll = app.correction_pane_layout().unwrap();
        assert_eq!(pane_after_scroll.action_row, action_row_before_scroll);
        assert_eq!(
            pane_after_scroll.provider_path_row,
            provider_path_row_before_scroll
        );
        assert_eq!(
            pane_after_scroll.provider_id_row,
            provider_id_row_before_scroll
        );
        assert_eq!(pane_after_scroll.load_config_row, load_row_before_scroll);
        assert_eq!(pane_after_scroll.export_path_row, export_row_before_scroll);
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::SnapshotForPreparation { batch_id: 2 })
        ));

        app.canvas_cursor_client = Some((f64::from(click_x), f64::from(click_y)));
        let promoted_mouse_hits_pane_action =
            app.winit_mouse_input_targets_pane_action(MouseButton::Left, ElementState::Pressed);
        if super::should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            app.direct_ui_pointer_owners.has_active_canvas_pointer(),
            app.direct_ui_pointer_owners.has_pending_direct_action(),
            promoted_mouse_hits_pane_action,
        ) {
            assert!(app.handle_correction_mouse_button(MouseButton::Left, ElementState::Pressed));
        }
        assert_eq!(
            app.next_project_batch_id, 3,
            "promoted mouse click must not queue a second snapshot"
        );
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::SnapshotForPreparation { batch_id: 2 })
        ));

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut acknowledgements = Vec::new();
        while !app.project_writer.as_ref().unwrap().is_idle() {
            acknowledgements.extend(app.project_writer.as_mut().unwrap().drain_acks());
            assert!(
                Instant::now() < deadline,
                "capture/snapshot ACK sequence timed out"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        acknowledgements.extend(app.project_writer.as_mut().unwrap().drain_acks());
        let [
            ProjectWriterAck::CaptureCommitted { records, .. },
            ProjectWriterAck::ConvertSnapshot { batch_id: 2, state },
        ] = acknowledgements.as_slice()
        else {
            panic!("expected ordered raw capture then Convert snapshot acknowledgements");
        };
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| matches!(
            &record.event,
            JournalEvent::PhysicalSample(sample) if sample.stroke_id.is_none()
        )));
        assert_eq!(state.physical_samples.len(), 3);
        assert!(
            state.physical_samples[1..]
                .iter()
                .all(|sample| sample.sample.stroke_id.is_none())
        );
        assert_eq!(state.stroke_starts.len(), 1);

        app.cancel_convert("test cleanup".to_owned());
        app.finish_project_writer().unwrap();
        let persisted = read_journal(&project_path).unwrap();
        assert_eq!(persisted.state.physical_samples.len(), 3);
        assert_eq!(persisted.state.stroke_starts.len(), 1);
        assert!(
            persisted.state.physical_samples[1..]
                .iter()
                .all(|sample| sample.sample.stroke_id.is_none())
        );
        fs::remove_dir_all(directory).unwrap();
    }

    fn wait_for_app(app: &mut ProbeApp, timeout: Duration, finished: impl Fn(&ProbeApp) -> bool) {
        let deadline = Instant::now() + timeout;
        while !finished(app) {
            app.drain_project_writer_acks();
            app.poll_convert();
            app.poll_export_worker();
            assert!(
                Instant::now() < deadline,
                "F4 mock pipeline did not reach its checkpoint"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_app_project_writer_idle(app: &mut ProbeApp, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            app.drain_project_writer_acks();
            if app
                .project_writer
                .as_ref()
                .is_some_and(ProjectWriterHandle::is_idle)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "project writer did not acknowledge the controller action"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn seed_long_id_line_cap_fixture(
        path: &std::path::Path,
        journal_id: &str,
        session_id: &str,
    ) -> (Vec<StrokeRef>, JournalReplayState, String) {
        let mut writer = JournalWriter::create(
            path.to_path_buf(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .expect("17-target line-cap journal must be new");
        let mut targets = Vec::new();
        for index in 0_u32..17 {
            let stroke_id = format!(
                "line-cap-{index:02}-{}",
                "x".repeat(MAX_JOURNAL_TEXT_BYTES - 12)
            );
            assert_eq!(stroke_id.len(), MAX_JOURNAL_TEXT_BYTES);
            let target = direct_target(journal_id, session_id, &stroke_id);
            let app_arrival_base = 10 + u128::from(index) * 3;
            writer
                .start_stroke(target.clone(), StrokeViewFrame::default(), app_arrival_base)
                .unwrap();
            let mut first = direct_sample(&target, u64::from(index + 1), i64::from(index));
            first.app_arrival_elapsed_ns = app_arrival_base + 1;
            writer.append_sample(first).unwrap();
            writer
                .commit_stroke(target.clone(), app_arrival_base + 2)
                .unwrap();
            targets.push(target);
        }
        drop(writer);

        let replay = read_journal(path).expect("17-target line-cap prefix must replay");
        let state = replay.state.clone();
        drop(replay);
        let prefix_hash = capacity_file_sha256(path);
        (targets, state, prefix_hash)
    }

    fn line_cap_test_directory(name: &str) -> (PathBuf, SenocrExportTempDirectory) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("lassoink-{name}-{}-{nonce}", std::process::id()));
        fs::create_dir(&directory).expect("create unique line-cap test directory");
        (directory.clone(), SenocrExportTempDirectory(directory))
    }

    fn append_synthetic_cap_metadata_rows(
        path: &std::path::Path,
        session_id: &str,
        first_sequence: u64,
        end_sequence_exclusive: u64,
    ) {
        let mut encoded = Vec::new();
        for sequence in first_sequence..end_sequence_exclusive {
            let record = JournalRecord {
                sequence,
                app_epoch_id: session_id.to_owned(),
                event: JournalEvent::Metadata(JournalMetadata {
                    scope: MetadataScope::Session,
                    scope_id: session_id.to_owned(),
                    source_api: None,
                    device_id: None,
                    key: format!("cap-fixture-{sequence}"),
                    value: "synthetic-full-record-cap".to_owned(),
                    provenance: "fixed test-only capacity fixture".to_owned(),
                    app_arrival_elapsed_ns: u128::from(sequence),
                }),
            };
            encoded.extend_from_slice(
                &encode_record_for_capacity_proof(&record)
                    .expect("synthetic metadata row must encode within line cap"),
            );
        }
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("synthetic journal must reopen for fixed metadata rows");
        file.write_all(&encoded)
            .expect("append fixed synthetic metadata rows");
        file.sync_all().expect("sync fixed synthetic metadata rows");
    }

    fn seed_full_record_cap_project(
        path: &std::path::Path,
        journal_id: &str,
        session_id: &str,
    ) -> (StrokeRef, PathBuf) {
        let mut writer = JournalWriter::create(
            path.to_path_buf(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("full-cap-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .expect("full-cap project fixture must be new");
        let committed_target = direct_target(journal_id, session_id, "visible-cap-fixture");
        writer
            .start_stroke(committed_target.clone(), StrokeViewFrame::default(), 10)
            .unwrap();
        let mut committed_sample = direct_sample(&committed_target, 1, 20);
        committed_sample.app_arrival_elapsed_ns = 11;
        writer.append_sample(committed_sample).unwrap();
        writer.commit_stroke(committed_target, 12).unwrap();

        let unfinished_target = direct_target(journal_id, session_id, "unfinished-cap-fixture");
        writer
            .start_stroke(unfinished_target.clone(), StrokeViewFrame::default(), 13)
            .unwrap();
        let mut unfinished_sample = direct_sample(&unfinished_target, 1, 30);
        unfinished_sample.app_arrival_elapsed_ns = 14;
        writer.append_sample(unfinished_sample).unwrap();
        assert_eq!(writer.replay_state().last_sequence, 5);
        writer.flush().unwrap();
        drop(writer);

        append_synthetic_cap_metadata_rows(
            path,
            session_id,
            6,
            journal::MAX_JOURNAL_RECORDS as u64,
        );
        let snapshot_path = default_snapshot_path(path);
        let mut snapshot_writer = JournalWriter::open_append(path.to_path_buf())
            .expect("near-cap prefix must reopen for a snapshot");
        assert_eq!(
            snapshot_writer.replay_state().last_sequence,
            journal::MAX_JOURNAL_RECORDS as u64 - 1
        );
        snapshot_writer
            .write_snapshot(&snapshot_path)
            .expect("record-cap fixture snapshot must be valid");
        drop(snapshot_writer);

        append_synthetic_cap_metadata_rows(
            path,
            session_id,
            journal::MAX_JOURNAL_RECORDS as u64,
            journal::MAX_JOURNAL_RECORDS as u64 + 1,
        );
        let full = read_journal(path).expect("synthetic record-cap project must be valid");
        assert_eq!(full.records.len(), journal::MAX_JOURNAL_RECORDS);
        assert!(full.state.active_strokes.contains_key(&unfinished_target));
        assert_eq!(full.state.physical_samples.len(), 2);
        (unfinished_target, snapshot_path)
    }

    #[test]
    #[ignore = "requires the guarded hosted Windows Winit/GDI job"]
    fn full_record_cap_open_project_renders_read_only_without_changing_source() {
        require_native_ui_test_opt_in();
        let (directory, _cleanup) = line_cap_test_directory("full-cap-readonly-open");
        let project_path = directory.join("full-cap-project.inkj");
        let journal_id = "full-cap-readonly-project";
        let session_id = "full-cap-readonly-session";
        let (unfinished_target, snapshot_path) =
            seed_full_record_cap_project(&project_path, journal_id, session_id);
        let journal_hash_before = capacity_file_sha256(&project_path);
        let snapshot_hash_before = capacity_file_sha256(&snapshot_path);
        let expected = read_journal(&project_path)
            .expect("full-cap journal must be readable before the GUI open")
            .state;
        assert_eq!(expected.last_sequence, journal::MAX_JOURNAL_RECORDS as u64);
        assert!(expected.active_strokes.contains_key(&unfinished_target));

        let observed = Arc::new(AtomicU8::new(0));
        let mut options = parse_run_options(&[
            "--session-dir".to_owned(),
            directory.to_string_lossy().into_owned(),
            "--open-project".to_owned(),
            project_path.to_string_lossy().into_owned(),
        ])
        .expect("actual --open-project options must parse");
        options.read_only_gui_observed = Some(Arc::clone(&observed));

        run_window(options).expect("full-cap --open-project must display the read-only canvas");
        assert_eq!(
            observed.load(Ordering::Acquire),
            11,
            "the Winit redraw must observe a record-cap read-only mode with a Used snapshot"
        );
        assert_eq!(capacity_file_sha256(&project_path), journal_hash_before);
        assert_eq!(capacity_file_sha256(&snapshot_path), snapshot_hash_before);
        assert!(
            fs::read_dir(&directory)
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| entry
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "tsv"))
        );
        let after = read_journal(&project_path)
            .expect("read-only GUI close must leave the full-cap source valid");
        assert_eq!(after.state, expected);
        assert_eq!(after.records.len(), journal::MAX_JOURNAL_RECORDS);
        assert!(after.state.active_strokes.contains_key(&unfinished_target));
        assert!(after.state.stroke_interruptions.is_empty());
        assert!(
            !after
                .state
                .metadata_history
                .iter()
                .any(|entry| entry.metadata.key == "project-finalization")
        );
    }

    #[test]
    fn oversized_edit_line_rejection_preserves_draft_and_direct_capture() {
        let (directory, _cleanup) = line_cap_test_directory("line-cap-controller-edit");
        let journal_id = "line-cap-controller-project";
        let session_id = PANE_SCROLL_SESSION_ID;
        let project_path = directory.join("project.inkj");
        let (targets, prefix_state, prefix_sha256) =
            seed_long_id_line_cap_fixture(&project_path, journal_id, session_id);
        assert_eq!(prefix_state.physical_samples.len(), 17);

        let writer = ProjectWriterHandle::spawn(
            JournalWriter::open_append(project_path.clone())
                .expect("line-cap prefix must reopen for controller checks"),
        )
        .unwrap();
        let mut app = make_test_app(
            project_path,
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            None,
            CanvasScene::default(),
            Instant::now(),
        );
        app.client_size = Some((1280, 720));
        app.canvas_origin = Some(CanvasOrigin {
            x_screen_px: 0,
            y_screen_px: 0,
        });
        let (correction_session, _, _, draft_text) = scroll_state_correction_session(journal_id);
        assert!(correction_session.is_dirty());
        app.correction_session = Some(correction_session);
        let draft_before = app.correction_session.as_ref().unwrap().text().to_owned();
        assert!(draft_before.contains(&draft_text));

        app.submit_project_edit(
            EditCommand::StrokeVisibility {
                targets: targets.clone(),
                visible: false,
            },
            "Oversized line-cap edit",
        );
        wait_for_app(&mut app, Duration::from_secs(10), |app| {
            app.correction_panel_status.contains("line-size limit")
        });
        assert!(app.project_incomplete_reason.is_none());
        assert!(app.project_capacity_recovery.is_none());
        assert!(app.correction_session.as_ref().unwrap().is_dirty());
        assert_eq!(
            app.correction_session.as_ref().unwrap().text(),
            draft_before
        );
        let after_rejected_edit = capacity_writer_journal_read(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(after_rejected_edit.state, prefix_state);
        drop(after_rejected_edit);
        assert_eq!(
            capacity_writer_file_sha256(
                app.project_writer.as_mut().unwrap(),
                Instant::now() + Duration::from_secs(10)
            ),
            prefix_sha256
        );

        app.submit_project_edit(
            EditCommand::StrokeVisibility {
                targets: vec![targets[0].clone()],
                visible: false,
            },
            "Smaller line-cap edit",
        );
        wait_for_app_project_writer_idle(&mut app, Duration::from_secs(10));
        assert!(app.project_incomplete_reason.is_none());
        assert!(app.project_capacity_recovery.is_none());
        let after_smaller_edit = capacity_writer_journal_read(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(
            after_smaller_edit.state.last_sequence,
            prefix_state.last_sequence + 1
        );
        assert_eq!(
            after_smaller_edit.state.physical_samples,
            prefix_state.physical_samples
        );
        drop(after_smaller_edit);

        for (message_sequence, message_kind, first_frame_id, first_qpc_count) in [
            (1, PointerMessageKind::Down, 1_000_000, 50_000_000),
            (2, PointerMessageKind::Up, 1_000_001, 50_000_001),
        ] {
            let batch = fixed_capacity_batch(
                message_sequence,
                message_kind,
                29,
                first_frame_id,
                first_qpc_count,
                1,
            );
            app.probe_state
                .borrow_mut()
                .record(ProbeRecord::DirectPenHistory(batch));
            app.process_pending_project_capture();
            wait_for_app_project_writer_idle(&mut app, Duration::from_secs(10));
            assert!(app.project_incomplete_reason.is_none());
            assert!(app.project_capacity_recovery.is_none());
        }
        assert_eq!(app.direct_input_tracker.active_stroke_count(), 0);
        assert!(app.correction_session.as_ref().unwrap().is_dirty());
        assert_eq!(
            app.correction_session.as_ref().unwrap().text(),
            draft_before
        );
        let after_direct_capture = capacity_writer_journal_read(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(
            after_direct_capture.state.last_sequence,
            prefix_state.last_sequence + 5
        );
        assert_eq!(after_direct_capture.state.physical_samples.len(), 19);
        assert!(after_direct_capture.state.active_strokes.is_empty());
        drop(after_direct_capture);
        assert_ne!(
            capacity_writer_file_sha256(
                app.project_writer.as_mut().unwrap(),
                Instant::now() + Duration::from_secs(10)
            ),
            prefix_sha256
        );

        app.correction_session.as_mut().unwrap().cancel();
        app.finish_project_writer().unwrap();
    }

    #[test]
    fn raw_capture_line_cap_retains_suffix_and_stops_only_capture() {
        let (directory, _cleanup) = line_cap_test_directory("line-cap-controller-capture");
        let journal_id = "line-cap-raw-capture-project";
        let session_id = "line-cap-raw-capture-session";
        let project_path = directory.join("project.inkj");
        let prefix_target = direct_target(journal_id, session_id, "existing-prefix-stroke");
        let mut seed_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        seed_writer
            .start_stroke(prefix_target.clone(), StrokeViewFrame::default(), 10)
            .unwrap();
        let mut prefix_sample = direct_sample(&prefix_target, 1, 1);
        prefix_sample.app_arrival_elapsed_ns = 11;
        seed_writer.append_sample(prefix_sample).unwrap();
        seed_writer
            .commit_stroke(prefix_target.clone(), 12)
            .unwrap();
        drop(seed_writer);
        let prefix_read = read_journal(&project_path).unwrap();
        let prefix_state = prefix_read.state.clone();
        drop(prefix_read);

        let writer = ProjectWriterHandle::spawn(
            JournalWriter::open_append(project_path.clone())
                .expect("raw capture line-cap prefix must reopen"),
        )
        .unwrap();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            None,
            CanvasScene::default(),
            Instant::now(),
        );
        app.client_size = Some((1280, 720));
        app.canvas_origin = Some(CanvasOrigin {
            x_screen_px: 0,
            y_screen_px: 0,
        });

        let long_value = "!".repeat(MAX_JOURNAL_TEXT_BYTES);
        let line_target = direct_target(journal_id, session_id, "line-cap-raw-target");
        let mut oversized_sample = direct_sample(&line_target, 1, 2);
        oversized_sample.app_arrival_elapsed_ns = 101;
        oversized_sample.config_id = Some(long_value.clone());
        let position = oversized_sample.position.as_mut().unwrap();
        position.coordinate_space = long_value.clone();
        position.units = long_value.clone();
        oversized_sample.pressure = Some(RawPressure {
            representation: long_value.clone(),
            units: long_value.clone(),
            value_raw: 512,
            mask_raw: Some(1),
            minimum_raw: Some(0),
            maximum_raw: Some(1024),
        });
        oversized_sample.native_timestamp = Some(NativeTimestamp {
            clock_domain: long_value.clone(),
            units: long_value.clone(),
            count_raw: 100,
            frequency_hz: Some(10_000_000),
        });
        oversized_sample.contact_range_state = Some(long_value.clone());
        oversized_sample.raw_payload = vec![0x5A; MAX_RAW_PAYLOAD_BYTES];
        let expected_suffix = vec![DirectCaptureEvent::PhysicalSample(Box::new(
            oversized_sample.clone(),
        ))];
        let capture_batch_id = app.allocate_project_batch_id().unwrap();
        let capture_events = vec![
            DirectCaptureEvent::StrokeStarted {
                target: line_target.clone(),
                view_frame: StrokeViewFrame::default(),
                app_arrival_elapsed_ns: 100,
            },
            expected_suffix[0].clone(),
        ];
        app.project_writer
            .as_mut()
            .unwrap()
            .try_capture_batch(capture_batch_id, capture_events)
            .unwrap();
        wait_for_app(&mut app, Duration::from_secs(10), |app| {
            app.project_capacity_recovery
                .as_ref()
                .is_some_and(|recovery| !recovery.global_capacity_stop)
        });
        let capture_recovery = app.project_capacity_recovery.as_ref().unwrap();
        assert_eq!(capture_recovery.limit, JournalStorageLimit::LineBytes);
        assert!(!capture_recovery.global_capacity_stop);
        assert!(
            app.project_incomplete_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("line-size limit"))
        );
        assert!(app.correction_panel_status.contains("line-size limit"));
        assert_eq!(app.unwritten_capture_batches.len(), 1);
        assert_eq!(app.unwritten_capture_batches[0].batch_id, capture_batch_id);
        assert_eq!(app.unwritten_capture_batches[0].events, expected_suffix);
        assert_eq!(
            direct_capture_sample_count(&app.unwritten_capture_batches[0].events),
            1
        );

        let durable_line_prefix = capacity_writer_journal_read(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(
            durable_line_prefix.state.last_sequence,
            prefix_state.last_sequence + 1
        );
        assert_eq!(
            durable_line_prefix.state.physical_samples.len(),
            prefix_state.physical_samples.len()
        );
        assert!(
            durable_line_prefix
                .state
                .active_strokes
                .contains_key(&line_target)
        );
        let durable_line_state = durable_line_prefix.state.clone();
        drop(durable_line_prefix);
        let durable_line_hash = capacity_writer_file_sha256(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );

        let later_target = direct_target(journal_id, session_id, "capture-after-line-stop");
        let mut later_sample = direct_sample(&later_target, 1, 3);
        later_sample.app_arrival_elapsed_ns = 202;
        let later_events = vec![
            DirectCaptureEvent::StrokeStarted {
                target: later_target,
                view_frame: StrokeViewFrame::default(),
                app_arrival_elapsed_ns: 200,
            },
            DirectCaptureEvent::PhysicalSample(Box::new(later_sample)),
        ];
        let later_batch_id = app.allocate_project_batch_id().unwrap();
        app.project_writer
            .as_mut()
            .unwrap()
            .try_capture_batch(later_batch_id, later_events.clone())
            .unwrap();
        wait_for_app(&mut app, Duration::from_secs(10), |app| {
            app.unwritten_capture_batches.len() == 2
        });
        assert_eq!(app.unwritten_capture_batches[1].batch_id, later_batch_id);
        assert_eq!(app.unwritten_capture_batches[1].events, later_events);
        assert_eq!(
            app.project_capacity_recovery.as_ref().unwrap().limit,
            JournalStorageLimit::LineBytes
        );
        assert!(
            !app.project_capacity_recovery
                .as_ref()
                .unwrap()
                .global_capacity_stop
        );
        let later_line_state = capacity_writer_journal_read(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(later_line_state.state, durable_line_state);
        drop(later_line_state);
        assert_eq!(
            capacity_writer_file_sha256(
                app.project_writer.as_mut().unwrap(),
                Instant::now() + Duration::from_secs(10)
            ),
            durable_line_hash
        );

        app.submit_project_edit(
            EditCommand::StrokeVisibility {
                targets: vec![prefix_target],
                visible: false,
            },
            "Small edit after capture line stop",
        );
        wait_for_app_project_writer_idle(&mut app, Duration::from_secs(10));
        assert!(
            app.project_incomplete_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("line-size limit"))
        );
        assert!(
            !app.project_capacity_recovery
                .as_ref()
                .unwrap()
                .global_capacity_stop
        );
        let after_small_edit = capacity_writer_journal_read(
            app.project_writer.as_mut().unwrap(),
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(
            after_small_edit.state.last_sequence,
            durable_line_state.last_sequence + 1
        );
        assert!(
            after_small_edit
                .state
                .active_strokes
                .contains_key(&line_target)
        );
        drop(after_small_edit);

        app.finish_project_writer().unwrap();
        drop(app);
        let finalized = read_journal(&project_path)
            .expect("raw line-cap failure remains readable after explicit test shutdown");
        assert!(finalized.state.active_strokes.is_empty());
        assert!(
            finalized
                .state
                .stroke_interruptions
                .iter()
                .any(|interruption| interruption.target == line_target)
        );
        assert_eq!(
            finalized.state.physical_samples.len(),
            prefix_state.physical_samples.len()
        );
        assert!(!finalized.state.edit_actions.iter().any(|action| {
            matches!(
                &action.command,
                EditCommand::StrokeVisibility {
                    targets,
                    visible: true
                } if targets.contains(&line_target)
            )
        }));
        let finalization = finalized
            .state
            .metadata_history
            .iter()
            .find(|entry| entry.metadata.key == "project-finalization")
            .expect("line-cap recovery close must persist an explicit incomplete note");
        assert!(finalization.metadata.value.contains("line-size limit"));
        assert!(
            finalization
                .metadata
                .value
                .contains("no pen-up or commit synthesized")
        );
    }

    fn wait_for_convert_completion(app: &mut ProbeApp, timeout: Duration) {
        wait_for_app(app, timeout, |app| app.pending_convert.is_none());
        assert_eq!(
            app.canvas_status,
            "Convert result was durably saved as a projection",
            "F4 production Convert ended before a projection was durably saved; provider code: {}",
            app.last_provider_error_code.as_deref().unwrap_or("none")
        );
    }

    #[test]
    #[ignore = "guarded hosted Windows production Convert/M4 mock path; synthetic only"]
    // This exercises the F4 controller and durable path, not the real pinned SenOCR model.
    fn f4_convert_mock_pipeline_persists_then_rejects_stale_view_and_capture_continues() {
        require_native_ui_test_opt_in();
        crate::provider_protocol::tests::require_provider_mock_test_opt_in();
        let mock = crate::provider_protocol::tests::compile_mock_worker();
        let project_path = mock.directory.join("f4-convert-project.inkj");
        let journal_id = "f4-convert-mock-project";
        let active_session_id = "f4-convert-mock-session";
        let target = direct_target(journal_id, active_session_id, "f4-selected-stroke");
        let initial_sample = direct_sample(&target, 1, 120);
        let frame = StrokeViewFrame::default();
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: active_session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target.clone(), frame, 1)
            .unwrap();
        journal_writer
            .append_sample(initial_sample.clone())
            .unwrap();
        journal_writer.commit_stroke(target.clone(), 2).unwrap();
        let initial_state = journal_writer.replay_state().clone();
        let mut scene =
            CanvasScene::from_journal(&initial_state, canvas::PROVISIONAL_DIRECT_SOURCE_API)
                .unwrap();
        scene.select_target(Some(target.clone())).unwrap();
        let writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let (provider_path, _provider_before_first, expected_first) = provider_for_expected_request(
            &mock.directory,
            &mock.executable,
            &initial_state,
            &target,
            active_session_id,
            1,
        );
        let (first_handshake, first_response) = response_frames(&expected_first.request);
        let first_arguments = vec!["ok".to_owned(), first_handshake, first_response];
        provider_config_path(&mock.directory, &mock.executable, &first_arguments);
        let first_provider = LocalConvertProviderV1::load(&provider_path, None).unwrap();
        let app_clock_origin = Instant::now();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            active_session_id.to_owned(),
            writer,
            Some(first_provider),
            scene,
            app_clock_origin,
        );

        // This is the same controller method reached by F4 in the real window.
        app.start_or_cancel_convert();
        wait_for_app(&mut app, Duration::from_secs(25), |app| {
            app.pending_convert.is_none()
                && app.canvas_status == "Convert result was durably saved as a projection"
        });
        assert!(app.project_writer.as_ref().unwrap().is_idle());
        let initial_pane = app.correction_pane_layout().unwrap();
        assert!(
            initial_pane
                .lines
                .iter()
                .any(|line| line == "Provider output (immutable):")
        );
        assert!(
            initial_pane
                .lines
                .iter()
                .any(|line| line.contains("F4 synthetic conversion result"))
        );
        assert!(
            initial_pane
                .lines
                .iter()
                .any(|line| line == "Model version: unavailable")
        );
        assert!(
            initial_pane
                .lines
                .iter()
                .any(|line| line == "Resource version: unavailable")
        );
        let provider_details_bottom_offset = initial_pane
            .scroll_regions
            .iter()
            .find(|region| region.section == CorrectionPaneTextSection::ProviderDetails)
            .map(|region| region.total_rows.saturating_sub(region.visible_rows))
            .unwrap();
        app.correction_pane_scroll.set(
            CorrectionPaneTextSection::ProviderDetails,
            provider_details_bottom_offset,
        );
        let pane = app.correction_pane_layout().unwrap();
        let provider_details_region = pane
            .scroll_regions
            .iter()
            .find(|region| region.section == CorrectionPaneTextSection::ProviderDetails)
            .unwrap();
        let provider_details = pane.lines[provider_details_region.row_range.clone()]
            .iter()
            .map(String::as_str)
            .collect::<String>();
        assert!(
            provider_details.contains("Native score")
                && provider_details.contains("unavailable (uncalibrated)")
        );
        assert!(pane.provider_path_row.is_some());
        assert!(pane.provider_id_row.is_some());
        assert!(pane.load_config_row.is_some());
        assert!(pane.export_path_row.is_some());
        assert!(
            pane.action_hit_targets
                .iter()
                .any(|(_, action)| { *action == CorrectionPaneAction::Export })
        );
        assert!(
            app.correction_session
                .as_ref()
                .is_some_and(|session| !session.is_dirty())
        );
        app.set_correction_focus(CorrectionPaneFocus::CorrectionEditor);
        assert!(
            app.correction_session
                .as_ref()
                .is_some_and(|session| session.text() == "F4 synthetic conversion result"
                    && !session.is_dirty())
        );
        app.canvas_origin = Some(CanvasOrigin::default());
        app.client_size = Some((960, 720));
        app.correction_session
            .as_mut()
            .unwrap()
            .insert_text(" corrected by user")
            .unwrap();
        let save_row = app.correction_pane_layout().unwrap().action_row.unwrap();
        let save_x = 600 + CORRECTION_PANE_PADDING_PX + 88;
        let save_y = CORRECTION_PANE_PADDING_PX
            + i32::try_from(save_row).unwrap() * CORRECTION_PANE_ROW_HEIGHT_PX
            + 2;
        app.probe_state
            .borrow_mut()
            .record(ProbeRecord::DirectPenHistory(direct_ui_batch(
                1,
                PointerMessageKind::Down,
                save_x,
                save_y,
            )));
        app.probe_state
            .borrow_mut()
            .record(ProbeRecord::DirectPenHistory(direct_ui_batch(
                2,
                PointerMessageKind::Up,
                save_x,
                save_y,
            )));
        app.process_pending_project_capture();
        assert!(
            app.pending_correction
                .as_ref()
                .is_some_and(|pending| pending.enqueued)
        );
        assert!(
            !app.project_writer.as_ref().unwrap().is_idle(),
            "raw pen and correction ACKs should still be pending"
        );
        app.canvas_cursor_client = Some((f64::from(save_x), f64::from(save_y)));
        let next_batch_after_direct_save = app.next_project_batch_id;
        let promoted_mouse_hits_pane_action =
            app.winit_mouse_input_targets_pane_action(MouseButton::Left, ElementState::Pressed);
        if super::should_process_winit_mouse_input(
            CaptureMode::DirectWmPointer,
            MouseMessageOrigin::PenPromoted { cursor_id: 7 },
            app.direct_ui_pointer_owners.has_active_canvas_pointer(),
            app.direct_ui_pointer_owners.has_pending_direct_action(),
            promoted_mouse_hits_pane_action,
        ) {
            assert!(app.handle_correction_mouse_button(MouseButton::Left, ElementState::Pressed));
        }
        assert_eq!(
            app.next_project_batch_id, next_batch_after_direct_save,
            "promoted Winit mouse click must not enqueue a second correction"
        );
        wait_for_app(&mut app, Duration::from_secs(10), |app| {
            app.pending_correction.is_none()
                && app.correction_panel_status.contains("durably saved")
        });
        assert!(
            app.correction_session.as_ref().is_some_and(
                |session| !session.is_dirty() && session.correction_history().len() == 1
            )
        );

        let snapshot_batch_id = app.allocate_project_batch_id().unwrap();
        app.project_writer
            .as_mut()
            .unwrap()
            .try_snapshot_for_convert(snapshot_batch_id)
            .unwrap();
        let current_state = loop {
            let mut found = None;
            for ack in app.project_writer.as_mut().unwrap().drain_acks() {
                match ack {
                    ProjectWriterAck::ConvertSnapshot { batch_id, state }
                        if batch_id == snapshot_batch_id =>
                    {
                        found = Some(*state)
                    }
                    other => {
                        panic!("unexpected snapshot ACK in guarded Convert fixture: {other:?}")
                    }
                }
            }
            if let Some(state) = found {
                break state;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(current_state.recognition_projections.len(), 1);
        assert_eq!(current_state.region_corrections.len(), 1);
        assert_eq!(current_state.physical_samples.len(), 3);
        assert!(
            current_state.physical_samples[1..]
                .iter()
                .all(|sample| sample.sample.stroke_id.is_none())
        );
        assert!(
            current_state.region_corrections[0].sequence
                > current_state.physical_samples[2].sequence
        );

        let (second_config_path, _provider_before_second, expected_second) =
            provider_for_expected_request(
                &mock.directory,
                &mock.executable,
                &current_state,
                &target,
                active_session_id,
                2,
            );
        assert_eq!(
            expected_first.request.region_id,
            expected_second.request.region_id
        );
        assert_ne!(
            expected_first.request.request_id,
            expected_second.request.request_id
        );
        assert_eq!(
            expected_first.request.input_view_id,
            expected_second.request.input_view_id
        );
        let (second_handshake, second_response) = response_frames(&expected_second.request);
        let ready_marker = mock.directory.join("f4-worker-ready.marker");
        let release_marker = mock.directory.join("f4-worker-release.marker");
        let _release_on_drop = ReleaseWorkerOnDrop(release_marker.clone());
        let second_arguments = vec![
            "ok-wait-release".to_owned(),
            second_handshake,
            second_response,
            ready_marker.to_string_lossy().into_owned(),
            release_marker.to_string_lossy().into_owned(),
        ];
        provider_config_path(&mock.directory, &mock.executable, &second_arguments);
        let second_provider = LocalConvertProviderV1::load(&second_config_path, None).unwrap();
        app.local_convert_provider = Some(second_provider);
        app.start_or_cancel_convert();
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            app.drain_project_writer_acks();
            app.poll_convert();
            let provider_running = app.pending_convert.as_ref().is_some_and(|pending| {
                matches!(&pending.phase, PendingConvertPhase::ProviderRunning)
            });
            if provider_running && ready_marker.exists() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mock did not consume the second M4 request"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Inject a durable logical edit after M4 submission but before the
        // ordered revalidation snapshot. Hold its ACK so the production
        // controller exercises its source/view revalidation rather than the
        // earlier UI gesture-cancellation branch.
        let move_batch_id = app.allocate_project_batch_id().unwrap();
        app.project_writer
            .as_mut()
            .unwrap()
            .try_edit_action(
                move_batch_id,
                app.app_clock_origin.elapsed().as_nanos(),
                EditCommand::Move {
                    target: target.clone(),
                    delta_x_raw: 9,
                    delta_y_raw: 0,
                    coordinate_space: "windows-screen-coordinates".to_owned(),
                    units: "screen-pixel".to_owned(),
                },
            )
            .unwrap();
        let mut moved_projection = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while moved_projection.is_none() {
            for ack in app.project_writer.as_mut().unwrap().drain_acks() {
                match ack {
                    ProjectWriterAck::EditCommitted {
                        batch_id,
                        projection,
                        ..
                    } if batch_id == move_batch_id => moved_projection = Some(*projection),
                    other => panic!("unexpected ACK before releasing mock: {other:?}"),
                }
            }
            assert!(
                Instant::now() < deadline,
                "logical edit did not durably acknowledge"
            );
            if moved_projection.is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        release_marker_guarded_write(&release_marker);

        wait_for_app(&mut app, Duration::from_secs(25), |app| {
            app.pending_convert.is_none()
                && app.canvas_status
                    == "Convert result is stale: current selected ink/view differs from its request"
        });
        app.canvas_scene
            .refresh_from_journal(moved_projection.as_ref().unwrap())
            .unwrap();
        app.note_convert_view_change();

        app.set_correction_focus(CorrectionPaneFocus::CorrectionEditor);
        app.correction_session
            .as_mut()
            .unwrap()
            .insert_text(" stale draft")
            .unwrap();
        app.save_correction();
        let correction_deadline = Instant::now() + Duration::from_secs(10);
        while app.pending_correction.is_some() {
            app.drain_project_writer_acks();
            assert!(
                Instant::now() < correction_deadline,
                "stale correction did not receive a recoverable writer response"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(app.correction_panel_status.contains("draft is retained"));
        assert!(
            app.correction_session
                .as_ref()
                .is_some_and(CorrectionSession::is_dirty)
        );

        let continued_target = direct_target(journal_id, active_session_id, "after-stale-capture");
        let continued_sample = direct_sample(&continued_target, 1, 240);
        let capture_events = vec![
            DirectCaptureEvent::StrokeStarted {
                target: continued_target.clone(),
                view_frame: frame,
                app_arrival_elapsed_ns: 40,
            },
            DirectCaptureEvent::PhysicalSample(Box::new(continued_sample.clone())),
            DirectCaptureEvent::StrokeCommitRequested {
                target: continued_target,
                app_arrival_elapsed_ns: 41,
            },
        ];
        app.apply_capture_preview_events(&capture_events).unwrap();
        let capture_batch_id = app.allocate_project_batch_id().unwrap();
        app.project_writer
            .as_mut()
            .unwrap()
            .try_capture_batch(capture_batch_id, capture_events)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.project_writer.as_ref().unwrap().is_idle() {
            app.drain_project_writer_acks();
            assert!(
                Instant::now() < deadline,
                "physical capture did not ACK after stale Convert"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        app.drain_project_writer_acks();
        app.finish_project_writer().unwrap();

        let persisted = read_journal(&project_path).unwrap();
        assert_eq!(persisted.state.recognition_projections.len(), 1);
        let projection = &persisted.state.recognition_projections[0].projection;
        assert_eq!(
            projection.candidates[0].recognized_text,
            "F4 synthetic conversion result"
        );
        assert_eq!(
            projection.input_modalities,
            Some(vec![ProjectionInputModalityV1::Raster])
        );
        assert!(projection.generated_raster.is_some());
        assert_eq!(persisted.state.physical_samples.len(), 4);
        assert_eq!(persisted.state.physical_samples[0].sample, initial_sample);
        assert!(
            persisted.state.physical_samples[1..3]
                .iter()
                .all(|sample| sample.sample.stroke_id.is_none())
        );
        assert_eq!(persisted.state.physical_samples[3].sample, continued_sample);
        assert!(persisted.state.edit_actions.iter().any(|action| {
            matches!(
                &action.command,
                EditCommand::Move { target: moved, .. } if moved == &target
            )
        }));
        assert_eq!(persisted.state.region_corrections.len(), 1);
        assert_eq!(
            persisted.state.region_corrections[0].correction.action,
            RegionCorrectionActionV1::SetText(
                "F4 synthetic conversion result corrected by user".to_owned()
            )
        );
    }

    #[test]
    fn full_writer_queue_retains_completed_execution_until_snapshot_retry() {
        let test_directory = std::env::temp_dir().join(format!(
            "lassoink-f4-queue-validation-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&test_directory).unwrap();
        let project_path = test_directory.join("queue-validation.inkj");
        let journal_id = "f4-queue-validation-project";
        let session_id = "f4-queue-validation-session";
        let target = direct_target(journal_id, session_id, "queue-validation-stroke");
        let frame = StrokeViewFrame::default();
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target.clone(), frame, 1)
            .unwrap();
        journal_writer
            .append_sample(direct_sample(&target, 1, 120))
            .unwrap();
        journal_writer.commit_stroke(target.clone(), 2).unwrap();
        let state = journal_writer.replay_state().clone();
        let config_path =
            provider_config_path(&test_directory, &std::env::current_exe().unwrap(), &[]);
        let provider = LocalConvertProviderV1::load(&config_path, None).unwrap();
        let request_id = "convert-f4-queue-validation-session-1";
        let cancellation = AtomicBool::new(false);
        let prepared = prepare_conversion(
            &state,
            std::slice::from_ref(&target),
            request_id,
            "line-1",
            &provider,
            &cancellation,
        )
        .unwrap();
        let execution = execution_for_request(&prepared.request);
        let mut scene = CanvasScene::from_journal(&state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target.clone())).unwrap();
        let mut writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        for batch_id in 1..=8 {
            writer.try_snapshot_for_convert(batch_id).unwrap();
        }
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            Some(provider),
            scene,
            Instant::now(),
        );
        app.next_project_batch_id = 9;
        app.pending_convert = Some(PendingConvert {
            generation: 1,
            project_generation: app.project_generation,
            view_generation: app.convert_view_generation,
            cancelled: false,
            selected_strokes_in_ui_order: vec![target.clone()],
            line_id: "line-1".to_owned(),
            request: Some(prepared.request.clone()),
            ink_binding: Some(prepared.ink_binding.clone()),
            generated_raster: prepared.generated_raster.clone(),
            phase: PendingConvertPhase::ProviderRunning,
        });
        app.handle_provider_poll(ProviderWorkerPoll::Outcome(Box::new(
            crate::provider_protocol::ProviderJobOutcome {
                request_id: request_id.to_owned(),
                outcome: Ok(execution),
            },
        )));
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::QueueSnapshotForValidation {
                batch_id: 9,
                execution,
            }) if execution.result.request_id == request_id
                && execution.result.candidates[0].recognized_text == "F4 synthetic conversion result"
        ));

        let drain_deadline = Instant::now() + Duration::from_secs(10);
        while !app.project_writer.as_ref().unwrap().is_idle() {
            app.drain_project_writer_acks();
            assert!(
                Instant::now() < drain_deadline,
                "snapshot ACK capacity did not drain"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::QueueSnapshotForValidation {
                batch_id: 9,
                execution,
            }) if execution.result.request_id == request_id
                && execution.result.candidates[0].recognized_text == "F4 synthetic conversion result"
        ));
        app.poll_convert();
        assert!(matches!(
            app.pending_convert.as_ref().map(|pending| &pending.phase),
            Some(PendingConvertPhase::SnapshotForValidation {
                batch_id: 9,
                execution,
            }) if execution.result.request_id == request_id
                && execution.result.candidates[0].recognized_text == "F4 synthetic conversion result"
        ));

        wait_for_app(&mut app, Duration::from_secs(10), |app| {
            app.pending_convert.is_none()
                && app.canvas_status == "Convert result was durably saved as a projection"
        });
        assert!(app.project_writer.as_ref().unwrap().is_idle());
        app.finish_project_writer().unwrap();
        let persisted = read_journal(&project_path).unwrap();
        assert_eq!(persisted.state.recognition_projections.len(), 1);
        assert_eq!(
            persisted.state.recognition_projections[0]
                .projection
                .projection_id,
            request_id
        );
        assert!(
            persisted.state.recognition_projections[0]
                .projection
                .generated_raster
                .is_some()
        );
        let _ = fs::remove_dir_all(test_directory);
    }

    #[test]
    #[ignore = "guarded hosted production F4, durable correction, and local export using the pinned SenOCR assets"]
    fn senocr_f4_convert_human_correction_export_e2e() {
        crate::provider_protocol::tests::require_senocr_m4_worker_test_opt_in();
        const MODEL_REVISION: &str = "1e70dff4ef0429b0d88a2b873fb5d03300af1a41";
        use sha2::{Digest, Sha256};

        let runner_temp = PathBuf::from(
            std::env::var_os("RUNNER_TEMP").expect("guarded hosted runner temporary directory"),
        );
        let production_proof_enabled =
            std::env::var("LASSOINK_SENOCR_EXPORT_PROOF_ENABLED").is_ok_and(|value| value == "1");
        let production_export_path = if production_proof_enabled {
            let path = PathBuf::from(
                std::env::var_os("LASSOINK_SENOCR_PRODUCTION_EXPORT_OUT")
                    .expect("guarded production export output path"),
            );
            assert!(path.is_absolute());
            assert_eq!(
                path.parent().and_then(|parent| parent.canonicalize().ok()),
                runner_temp.canonicalize().ok()
            );
            assert!(!path.exists(), "production export destination must be new");
            Some(path)
        } else {
            None
        };
        let production_proof_dir = if production_proof_enabled {
            let path = PathBuf::from(
                std::env::var_os("LASSOINK_SENOCR_EXPORT_PROOF_DIR")
                    .expect("guarded production export proof directory"),
            );
            assert!(path.is_absolute());
            assert_eq!(
                path.parent().and_then(|parent| parent.canonicalize().ok()),
                runner_temp.canonicalize().ok()
            );
            fs::create_dir(&path).expect("create fresh production export proof directory");
            Some(path)
        } else {
            None
        };
        let shared_dir = PathBuf::from(
            std::env::var_os("LASSOINK_SENOCR_E2E_SHARED_DIR")
                .expect("guarded SenOCR shared directory"),
        );
        assert!(runner_temp.is_absolute() && shared_dir.is_absolute());
        assert_eq!(
            shared_dir
                .parent()
                .and_then(|parent| parent.canonicalize().ok()),
            runner_temp.canonicalize().ok()
        );
        fs::create_dir(&shared_dir).expect("create fresh guarded F4 shared directory");
        let _shared_directory_guard = SenocrExportTempDirectory(shared_dir.clone());
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let test_directory = shared_dir.join(format!("f4-export-{}-{nonce}", process::id()));
        fs::create_dir(&test_directory).expect("create unique F4 export test directory");
        let _test_directory_guard = SenocrExportTempDirectory(test_directory.clone());

        let python_executable = PathBuf::from(
            std::env::var_os("LASSOINK_SENOCR_PYTHON").expect("guarded pinned Python executable"),
        );
        let asset_root = PathBuf::from(
            std::env::var_os("LASSOINK_SENOCR_ASSET_ROOT")
                .expect("guarded 12-asset SenOCR fixture"),
        );
        let worker_script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/senocr_fp32_worker.py");
        assert!(python_executable.is_absolute() && asset_root.is_absolute());
        assert!(worker_script.is_absolute() && asset_root.is_dir());

        let provider_config_path = test_directory.join("senocr-f4-export-provider.json");
        let provider_config = serde_json::json!({
            "schema_version": 1,
            "providers": [{
                "provider_id": "senocr-v1-fp32-local",
                "executable_path": python_executable.to_string_lossy(),
                "arguments": [worker_script.to_string_lossy()],
                "protocol_configuration": {
                    "configuration_id": "senocr-v1-fp32-local",
                    "values": {
                        "asset_root": asset_root.to_string_lossy(),
                        "model_id": "VietAlphaLabs/SenOCR-Vi",
                        "model_revision": MODEL_REVISION,
                    }
                },
                "requested_input_modalities": ["raster"],
                "language_hints": ["vi-VN"]
            }]
        });
        fs::write(
            &provider_config_path,
            serde_json::to_vec(&provider_config).unwrap(),
        )
        .expect("write local test-only provider configuration");
        let provider = LocalConvertProviderV1::load(&provider_config_path, None)
            .unwrap_or_else(|_| panic!("guarded SenOCR provider configuration was rejected"));

        let project_path = test_directory.join("senocr-f4-export-project.inkj");
        let journal_id = "senocr-f4-export-project";
        let session_id = "senocr-f4-export-session";
        let target = direct_target(journal_id, session_id, "senocr-f4-export-stroke");
        let frame = StrokeViewFrame::default();
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target.clone(), frame, 1)
            .unwrap();
        journal_writer
            .append_sample(direct_sample(&target, 1, 120))
            .unwrap();
        journal_writer.commit_stroke(target.clone(), 2).unwrap();
        let initial_state = journal_writer.replay_state().clone();

        // The earlier M4 E2E removes its shared directory after the guarded
        // worker parity check. Rebuild this F4 fixture from the same canonical
        // render plan used by production Convert so the worker can verify its
        // PNG decode against the exact selected source pixels.
        let raster_plan =
            build_canonical_raster_projection_plan(&initial_state, std::slice::from_ref(&target))
                .unwrap();
        let raster_spec = CanonicalRasterProjectionSpecV1::new(
            CONVERT_RASTER_WIDTH_PX,
            CONVERT_RASTER_HEIGHT_PX,
            raster_plan
                .source_crop_with_padding(CONVERT_RASTER_SOURCE_PADDING_PX)
                .unwrap(),
        );
        let raster_geometry =
            transform_canonical_raster_geometry(&raster_plan, &raster_spec).unwrap();
        let raster_image = render_canonical_raster(&raster_geometry).unwrap();
        let (raster_width, raster_height, raster_stride) =
            raster_image.output_dimensions_and_stride();
        assert_eq!(
            (raster_width, raster_height),
            (CONVERT_RASTER_WIDTH_PX, CONVERT_RASTER_HEIGHT_PX)
        );
        let rgba = raster_image.rgba8_premultiplied_srgb_top_down();
        assert_eq!(
            rgba.len(),
            (raster_stride as usize) * (raster_height as usize)
        );
        assert!(
            rgba.len()
                <= (CONVERT_RASTER_WIDTH_PX as usize) * (CONVERT_RASTER_HEIGHT_PX as usize) * 4
        );
        let mut parity_baseline = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(shared_dir.join("canonical-rgba.bin"))
            .expect("create test-only F4 canonical pixel baseline");
        std::io::Write::write_all(&mut parity_baseline, rgba)
            .expect("write test-only F4 canonical pixel baseline");
        std::io::Write::flush(&mut parity_baseline)
            .expect("flush test-only F4 canonical pixel baseline");
        parity_baseline
            .sync_all()
            .expect("sync test-only F4 canonical pixel baseline");
        drop(parity_baseline);

        let mut scene =
            CanvasScene::from_journal(&initial_state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target.clone())).unwrap();
        let writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            Some(provider),
            scene,
            Instant::now(),
        );
        app.client_size = Some((960, 720));

        // This is the production controller path invoked by F4; the selected
        // source is synthetic ink and the worker uses only the pinned assets.
        app.start_or_cancel_convert();
        wait_for_convert_completion(&mut app, Duration::from_secs(300));
        assert!(app.project_writer.as_ref().unwrap().is_idle());
        let projection = app.correction_session.as_ref().unwrap().projection();
        let projection_id = app
            .correction_session
            .as_ref()
            .unwrap()
            .projection_id()
            .to_owned();
        assert_eq!(projection.provider.provider_id, "senocr-v1-fp32-local");
        assert_eq!(
            projection.provider.model_version.as_deref(),
            Some(MODEL_REVISION)
        );
        let provider_version = projection.provider.provider_version.clone();
        let resource_version = projection
            .provider
            .resource_version
            .clone()
            .expect("pinned SenOCR worker reports its runtime profile");
        let configuration_fingerprint = projection.provider.configuration_fingerprint.clone();
        assert_eq!(projection.ink.selected_strokes, vec![target.clone()]);
        assert!(
            projection
                .candidates
                .iter()
                .any(|candidate| candidate.rank == 0)
        );

        let human_text =
            "Human NFD e\u{301}\nsecond line <safe> [plain](https://not-a-reference.invalid)";
        app.set_correction_focus(CorrectionPaneFocus::CorrectionEditor);
        let session = app.correction_session.as_mut().unwrap();
        session.select_all();
        session.insert_text(human_text).unwrap();
        app.save_correction();
        wait_for_app(&mut app, Duration::from_secs(20), |app| {
            app.pending_correction.is_none()
                && app.correction_session.as_ref().is_some_and(|session| {
                    !session.is_dirty()
                        && session.correction_history().len() == 1
                        && session.effective_text() == Some(human_text)
                })
        });

        let export_path =
            production_export_path.unwrap_or_else(|| test_directory.join("selected-region-bundle"));
        app.export_path_editor
            .insert_text(&export_path.to_string_lossy())
            .unwrap();
        app.dispatch_pane_action(CorrectionPaneAction::ToggleDocx);
        app.dispatch_pane_action(CorrectionPaneAction::TogglePdf);
        assert_eq!(
            app.export_formats.selected_names(),
            "Markdown, HTML, DOCX, PDF"
        );
        let pane = app.correction_pane_layout().unwrap();
        assert!(
            pane.action_hit_targets
                .iter()
                .any(|(_, action)| *action == CorrectionPaneAction::Export)
        );
        app.dispatch_pane_action(CorrectionPaneAction::Export);
        wait_for_app(&mut app, Duration::from_secs(30), |app| {
            app.pending_export.is_none() && app.correction_panel_status.contains("export completed")
        });

        let markdown = fs::read_to_string(export_path.join("document.md")).unwrap();
        let html = fs::read_to_string(export_path.join("index.html")).unwrap();
        let png = fs::read(export_path.join("assets/selected-region.png")).unwrap();
        let docx = fs::read(export_path.join("document.docx")).unwrap();
        let pdf = fs::read(export_path.join("document.pdf")).unwrap();
        assert!(markdown.contains("Human NFD e\u{301}"));
        assert!(markdown.contains("assets/selected-region.png"));
        assert!(markdown.contains("Selection binding SHA-256"));
        assert!(markdown.contains("Projection identity SHA-256"));
        assert!(markdown.contains("Correction identity SHA-256"));
        assert!(markdown.contains("Export raster spec SHA-256"));
        assert!(markdown.contains("Export PNG SHA-256"));
        assert!(!markdown.contains("](https://not-a-reference.invalid)"));
        assert!(html.contains("Human NFD e\u{301}"));
        assert!(html.contains("&lt;safe&gt;"));
        assert!(!html.contains("<safe>"));
        for private_path in [
            &asset_root,
            &provider_config_path,
            &project_path,
            &python_executable,
            &worker_script,
            &shared_dir,
            &test_directory,
            &export_path,
        ] {
            let private_path_text = private_path.to_string_lossy();
            assert!(!markdown.contains(private_path_text.as_ref()));
            assert!(!html.contains(private_path_text.as_ref()));
        }
        assert!(!markdown.contains("senocr-v1-fp32-local"));
        assert!(!html.contains("senocr-v1-fp32-local"));
        assert!(markdown.contains("Provider version:"));
        assert!(html.contains("Provider version"));
        assert!(html.contains(provider_version.as_str()));
        assert!(html.contains("Resource version"));
        assert!(html.contains(resource_version.as_str()));
        assert!(html.contains("Provider configuration fingerprint SHA-256"));
        assert!(!html.contains(configuration_fingerprint.as_str()));
        assert!(markdown.contains(MODEL_REVISION));
        assert!(html.contains(MODEL_REVISION));
        assert!(html.contains("src=\"assets/selected-region.png\""));
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() <= canvas::MAX_CANONICAL_RASTER_PNG_BYTES);
        assert!(docx.starts_with(b"PK\x03\x04"));
        assert!(docx.len() <= 4 * 1024 * 1024);
        assert!(pdf.starts_with(b"%PDF-"));
        assert!(pdf.len() <= 8 * 1024 * 1024);

        app.finish_project_writer().unwrap();
        let persisted = read_journal(&project_path).unwrap();
        assert_eq!(persisted.state.recognition_projections.len(), 1);
        assert_eq!(persisted.state.region_corrections.len(), 1);
        assert!(matches!(
            &persisted.state.region_corrections[0].correction.action,
            RegionCorrectionActionV1::SetText(text) if text == human_text
        ));
        if let Some(proof_dir) = production_proof_dir {
            let provenance_labels = [
                "Provenance schema",
                "Binding kind",
                "Logical revision",
                "Snapshot sequence",
                "Projection source sequence",
                "Ink binding SHA-256",
                "Selected stroke count",
                "Bound source sample count",
                "Selection binding SHA-256",
                "Projection identity SHA-256",
                "Correction identity SHA-256",
                "Provider identity SHA-256",
                "Provider version",
                "Model version",
                "Resource version",
                "Provider configuration fingerprint SHA-256",
                "Export raster source SHA-256",
                "Export raster spec SHA-256",
                "Export PNG SHA-256",
                "Export raster artifact SHA-256",
                "Export PNG dimensions",
            ];
            let expected_provenance = provenance_labels
                .iter()
                .map(|label| {
                    let prefix = format!("- {label}: ");
                    let value = markdown
                        .lines()
                        .find_map(|line| line.strip_prefix(&prefix))
                        .unwrap_or_else(|| panic!("Markdown provenance field missing: {label}"));
                    serde_json::json!({ "label": label, "value": value })
                })
                .collect::<Vec<_>>();
            let private_paths = [
                &asset_root,
                &provider_config_path,
                &project_path,
                &python_executable,
                &worker_script,
                &shared_dir,
                &test_directory,
                &export_path,
                &proof_dir,
            ];
            let mut private_values = private_paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            private_values.extend(
                private_paths
                    .iter()
                    .filter_map(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned()),
            );
            private_values.extend([
                journal_id.to_owned(),
                session_id.to_owned(),
                target.stroke_id.clone(),
                projection_id,
                persisted.state.region_corrections[0]
                    .correction
                    .correction_id
                    .clone(),
                configuration_fingerprint.clone(),
                "senocr-v1-fp32-local".to_owned(),
                "VietAlphaLabs/SenOCR-Vi".to_owned(),
                proof_dir
                    .join("manifest.json")
                    .to_string_lossy()
                    .into_owned(),
                proof_dir
                    .join("expected-human-text.txt")
                    .to_string_lossy()
                    .into_owned(),
            ]);
            private_values.retain(|value| !value.is_empty());
            let provider_transcript = persisted.state.recognition_projections[0]
                .projection
                .candidates
                .iter()
                .find(|candidate| candidate.rank == 0)
                .map(|candidate| candidate.recognized_text.as_str())
                .unwrap_or_default();
            for segment in provider_transcript
                .split(['\r', '\n'])
                .filter(|segment| segment.chars().count() >= 8)
            {
                if !human_text.contains(segment) {
                    private_values.push(segment.to_owned());
                }
            }
            let png_digest: [u8; 32] = Sha256::digest(&png).into();
            let png_sha256 = crate::export::hex_sha256(&png_digest).unwrap();
            let manifest = serde_json::json!({
                "schema_version": 1,
                "expected_source": human_text,
                "state_label": "Transcript source: saved user correction.",
                "fallback_alt_text": "Original selected ink",
                "png_sha256": png_sha256,
                "expected_provenance": expected_provenance,
                "forbidden_values": private_values,
                "model_revision": MODEL_REVISION,
            });
            let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
            let manifest_path = proof_dir.join("manifest.json");
            let mut manifest_file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(manifest_path)
                .expect("create fresh temporary production export proof manifest");
            std::io::Write::write_all(&mut manifest_file, &manifest_bytes)
                .expect("write temporary production export proof manifest");
            std::io::Write::flush(&mut manifest_file)
                .expect("flush temporary production export proof manifest");
            manifest_file
                .sync_all()
                .expect("sync temporary production export proof manifest");
            let expected_text_path = proof_dir.join("expected-human-text.txt");
            let mut expected_text_file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(expected_text_path)
                .expect("create fresh temporary production source text");
            std::io::Write::write_all(&mut expected_text_file, human_text.as_bytes())
                .expect("write temporary production source text");
            std::io::Write::flush(&mut expected_text_file)
                .expect("flush temporary production source text");
            expected_text_file
                .sync_all()
                .expect("sync temporary production source text");
        }
    }

    fn release_marker_guarded_write(path: &std::path::Path) {
        fs::write(path, b"release").unwrap();
    }

    #[test]
    fn readonly_verified_view_allows_selection_copy_and_frozen_exports_without_writes() {
        let test_directory = std::env::temp_dir().join(format!(
            "lassoink-readonly-export-{}-{}",
            process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&test_directory).unwrap();
        let _test_directory_guard = SenocrExportTempDirectory(test_directory.clone());
        let project_path = test_directory.join("readonly-projection-project.inkj");
        let snapshot_path = default_snapshot_path(&project_path);
        let journal_id = "readonly-projection-project";
        let session_id = PANE_SCROLL_SESSION_ID;
        let target_a = direct_target(journal_id, session_id, "pane-scroll-correction-source");
        let target_b = direct_target(journal_id, session_id, "readonly-other-ink");
        let (session_fixture, _, saved_text, _) = scroll_state_correction_session(journal_id);
        let projection_id = session_fixture.projection().projection_id.clone();
        let mut projection = session_fixture.projection().clone();
        let private_provider_id = r"C:\private\provider-id".to_owned();
        let private_provider_version = r"C:\private\provider-version".to_owned();
        let private_model_version = r"C:\private\model-version".to_owned();
        let private_resource_version = r"C:\private\resource-version".to_owned();
        let private_configuration_id = r"C:\private\provider-configuration".to_owned();
        let private_configuration_fingerprint =
            projection.provider.configuration_fingerprint.clone();
        projection.provider.provider_id = private_provider_id.clone();
        projection.provider.provider_version = private_provider_version.clone();
        projection.provider.model_version = Some(private_model_version.clone());
        projection.provider.resource_version = Some(private_resource_version.clone());
        projection.provider.configuration_id = private_configuration_id.clone();
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target_a.clone(), StrokeViewFrame::default(), 1)
            .unwrap();
        journal_writer
            .append_sample(direct_sample(&target_a, 1, 120))
            .unwrap();
        journal_writer.commit_stroke(target_a.clone(), 3).unwrap();
        journal_writer
            .start_stroke(target_b.clone(), StrokeViewFrame::default(), 4)
            .unwrap();
        let mut target_b_sample = direct_sample(&target_b, 1, 300);
        target_b_sample.app_arrival_elapsed_ns = 5;
        journal_writer.append_sample(target_b_sample).unwrap();
        journal_writer.commit_stroke(target_b.clone(), 6).unwrap();
        projection.ink.logical_revision = journal_writer.replay_state().logical_revision;
        projection.ink.last_sequence = journal_writer.replay_state().last_sequence;
        journal_writer
            .append_recognition_projection_record(projection.clone(), 7)
            .unwrap();
        journal_writer
            .append_region_correction_record(
                RegionCorrectionV1 {
                    correction_id: "readonly-saved-correction".to_owned(),
                    projection_id: projection_id.clone(),
                    ink: projection.ink.clone(),
                    action: crate::journal::RegionCorrectionActionV1::SetText(saved_text.clone()),
                },
                8,
            )
            .unwrap();
        journal_writer.write_snapshot(&snapshot_path).unwrap();
        journal_writer.flush().unwrap();
        drop(journal_writer);
        let canonical = read_journal(&project_path).unwrap();
        let journal_hash_before = capacity_file_sha256(&project_path);
        let snapshot_hash_before = capacity_file_sha256(&snapshot_path);
        let readonly_formats = export::ExportFormats {
            markdown: true,
            html: true,
            docx: true,
            pdf: true,
        };
        let expected_projection_bundle = export::build_selected_region_bundle_with_formats(
            &canonical.state,
            &projection_id,
            &projection.ink,
            std::slice::from_ref(&target_a),
            readonly_formats,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .expect("canonical production builder must render the exact readonly projection ink");
        let mut scene =
            CanvasScene::from_journal(&canonical.state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target_a.clone())).unwrap();

        let dummy_path = test_directory.join("readonly-controller-dummy.inkj");
        let dummy_writer = JournalWriter::create(
            dummy_path,
            JournalHeader {
                journal_id: "readonly-controller-dummy".to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            ProjectWriterHandle::spawn(dummy_writer).unwrap(),
            None,
            scene,
            Instant::now(),
        );
        app.finish_project_writer()
            .expect("controller fixture writer must close independently of source project");

        let candidate =
            journal::JournalOpenCandidate::open_shared_for_test(project_path.clone()).unwrap();
        let mode = candidate
            .start_current_schema(
                &snapshot_path,
                StartupSessionBatch {
                    session_id: "readonly-ui-session-must-not-append".to_owned(),
                    started_at_unix_ns: 1_800_000_000_000_000_000,
                    config_id: Some("readonly-ui-config".to_owned()),
                    provenance: "synthetic read-only UI fixture".to_owned(),
                    metadata: vec![JournalMetadata {
                        scope: MetadataScope::Session,
                        scope_id: "readonly-ui-session-must-not-append".to_owned(),
                        source_api: None,
                        device_id: None,
                        key: "readonly-startup-must-not-append".to_owned(),
                        value: "synthetic".to_owned(),
                        provenance: "synthetic read-only UI fixture".to_owned(),
                        app_arrival_elapsed_ns: 0,
                    }],
                    preflight_only_metadata: Vec::new(),
                },
            )
            .unwrap();
        let ProjectStartupMode::ReadOnly(readonly) = mode else {
            panic!("an active shared reader must produce a read-only project view")
        };
        assert_eq!(
            readonly.reason,
            journal::ReadOnlyProjectReason::ReadOnlyLease
        );
        assert_eq!(readonly.snapshot_disposition, SnapshotDisposition::Used);
        assert_eq!(readonly.state.as_ref(), &canonical.state);
        let correction_session = CorrectionSession::open(&readonly.state, &projection_id).unwrap();
        assert!(!correction_session.is_dirty());

        app.read_only_project = Some(readonly);
        app.project_writer = None;
        app.session_writer = None;
        app.session_path = None;
        app.session_writer_failed = true;
        app.local_convert_provider = None;
        app.correction_session = Some(correction_session);
        app.correction_panel_status = read_only_project_status(
            app.read_only_project
                .as_ref()
                .expect("read-only test context is installed"),
        );
        app.client_size = Some((960, 720));
        app.canvas_origin = Some(CanvasOrigin {
            x_screen_px: 0,
            y_screen_px: 0,
        });
        app.project_window_launch_override = Some(Vec::new());
        app.export_formats = readonly_formats;
        let competing_writer_error = match JournalWriter::open_append(project_path.clone()) {
            Err(error) => error,
            Ok(_) => panic!("verified read-only view must retain its shared source lease"),
        };
        assert_eq!(
            competing_writer_error.kind,
            journal::JournalErrorKind::WriterLeaseBusy
        );
        app.set_canvas_tool(CanvasTool::Select);
        let layout = app.correction_pane_layout().unwrap();
        let actions = layout
            .action_hit_targets
            .iter()
            .map(|(_, action)| *action)
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            vec![CorrectionPaneAction::Copy, CorrectionPaneAction::Export]
        );
        assert!(layout.provider_path_row.is_none());
        assert!(layout.provider_id_row.is_none());
        assert!(layout.load_config_row.is_none());
        assert!(layout.export_path_row.is_some());
        assert!(layout.lines.iter().any(|line| line.contains("READ ONLY")));
        assert_eq!(
            app.read_only_correction_copy_payload().as_deref(),
            Some(saved_text.as_str())
        );
        app.dispatch_pane_action(CorrectionPaneAction::Copy);
        assert!(
            app.correction_panel_status
                .contains("Clipboard is unavailable")
        );

        let correction_text_before = app.correction_session.as_ref().unwrap().text().to_owned();
        app.correction_focus = CorrectionPaneFocus::CorrectionEditor;
        app.focused_insert_text("forbidden readonly edit");
        app.handle_ime_event(Ime::Commit("forbidden IME edit".to_owned()));
        assert!(!app.correction_session.as_ref().unwrap().is_dirty());
        assert_eq!(
            app.correction_session.as_ref().unwrap().text(),
            correction_text_before
        );
        assert!(!app.set_correction_focus(CorrectionPaneFocus::ProviderConfigPath));
        app.dispatch_pane_action(CorrectionPaneAction::Save);
        app.dispatch_pane_action(CorrectionPaneAction::Reset);
        app.dispatch_pane_action(CorrectionPaneAction::Cancel);
        app.dispatch_pane_action(CorrectionPaneAction::LoadProviderConfig);
        app.submit_project_edit(
            EditCommand::StrokeVisibility {
                targets: vec![target_a.clone()],
                visible: false,
            },
            "readonly test edit",
        );
        app.submit_project_undo_redo(false, "readonly undo");
        app.queue_selected_move_from_view(10.0, 0.0);
        app.set_canvas_tool(CanvasTool::Pen);
        app.start_or_cancel_convert();
        assert_eq!(app.canvas_scene.tool(), CanvasTool::Select);
        assert!(app.project_writer.is_none());
        assert!(app.pending_correction.is_none());
        assert!(app.pending_convert.is_none());
        assert!(app.provider_worker.is_none());
        assert_eq!(
            app.correction_session.as_ref().unwrap().text(),
            correction_text_before
        );
        assert_eq!(
            app.read_only_correction_copy_payload().as_deref(),
            Some(saved_text.as_str())
        );

        app.dispatch_pane_action(CorrectionPaneAction::NewProject);
        app.dispatch_pane_action(CorrectionPaneAction::OpenProject);
        assert_eq!(app.project_window_launch_override, Some(vec![false, true]));

        let first_export = test_directory.join("readonly-projection-export");
        app.export_path_editor =
            CorrectionTextEditor::new(&first_export.to_string_lossy()).unwrap();
        app.start_export();
        assert!(matches!(
            app.pending_export.as_ref().map(|pending| &pending.source),
            Some(PendingExportSource::ReadOnlyVerified {
                source,
                ..
            }) if matches!(
                source.as_ref(),
                PendingExportSource::Projection { projection_id: id, .. }
                    if id == &projection_id
            )
        ));
        assert!(
            app.pending_export
                .as_ref()
                .is_some_and(|pending| pending.read_only_lease.is_some())
        );
        wait_for_app(&mut app, Duration::from_secs(60), |app| {
            app.pending_export.is_none() && app.correction_panel_status.contains("export completed")
        });
        let markdown = fs::read_to_string(first_export.join("document.md")).unwrap();
        let html = fs::read_to_string(first_export.join("index.html")).unwrap();
        let png = fs::read(first_export.join("assets/selected-region.png")).unwrap();
        let docx = fs::read(first_export.join("document.docx")).unwrap();
        let pdf = fs::read(first_export.join("document.pdf")).unwrap();
        let markdown_saved_text = saved_text.replace('-', "\\-");
        assert!(markdown.contains(&markdown_saved_text));
        assert!(markdown.contains("Projection identity SHA-256"));
        assert!(html.contains(&saved_text));
        assert!(html.contains("src=\"assets/selected-region.png\""));
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() <= canvas::MAX_CANONICAL_RASTER_PNG_BYTES);
        assert_eq!(png, expected_projection_bundle.selected_ink_png);
        assert!(docx.starts_with(b"PK\x03\x04"));
        assert!(pdf.starts_with(b"%PDF-"));
        let private_values = [
            test_directory.to_string_lossy().into_owned(),
            project_path.to_string_lossy().into_owned(),
            snapshot_path.to_string_lossy().into_owned(),
            first_export.to_string_lossy().into_owned(),
            journal_id.to_owned(),
            session_id.to_owned(),
            target_a.stroke_id.clone(),
            target_b.stroke_id.clone(),
            projection_id.clone(),
            "readonly-saved-correction".to_owned(),
            private_provider_id,
            private_provider_version,
            private_model_version,
            private_resource_version,
            private_configuration_id,
            private_configuration_fingerprint,
        ];
        for value in &private_values {
            assert!(
                !markdown.contains(value),
                "Markdown leaked private value {value}"
            );
            assert!(!html.contains(value), "HTML leaked private value {value}");
        }
        let published_files = [
            "document.md",
            "index.html",
            "document.docx",
            "document.pdf",
            "assets/selected-region.png",
        ];
        let published_hashes = published_files
            .iter()
            .map(|name| capacity_file_sha256(&first_export.join(name)))
            .collect::<Vec<_>>();
        app.start_export();
        wait_for_app(&mut app, Duration::from_secs(60), |app| {
            app.pending_export.is_none() && app.correction_panel_status.contains("already exists")
        });
        for (name, expected_hash) in published_files.iter().zip(&published_hashes) {
            let current_hash = capacity_file_sha256(&first_export.join(name));
            assert_eq!(
                current_hash.as_str(),
                expected_hash.as_str(),
                "no-clobber export changed the existing {name} file"
            );
        }

        app.canvas_cursor_client = Some((300.0, 160.0));
        app.handle_canvas_mouse_button(MouseButton::Left, ElementState::Pressed);
        app.handle_canvas_mouse_button(MouseButton::Left, ElementState::Released);
        assert_eq!(
            app.canvas_scene.selected_targets().unwrap(),
            vec![target_b.clone()]
        );
        assert!(
            app.read_only_correction_copy_payload().is_none(),
            "saved correction text must not be copied for another ink selection"
        );
        let second_export = test_directory.join("readonly-ink-only-export");
        app.export_path_editor =
            CorrectionTextEditor::new(&second_export.to_string_lossy()).unwrap();
        app.start_export();
        assert!(matches!(
            app.pending_export.as_ref().map(|pending| &pending.source),
            Some(PendingExportSource::ReadOnlyVerified {
                source,
                ..
            }) if matches!(source.as_ref(), PendingExportSource::InkOnly { .. })
        ));
        wait_for_app(&mut app, Duration::from_secs(60), |app| {
            app.pending_export.is_none() && app.correction_panel_status.contains("export completed")
        });
        let ink_only_markdown = fs::read_to_string(second_export.join("document.md")).unwrap();
        let ink_only_html = fs::read_to_string(second_export.join("index.html")).unwrap();
        let ink_only_png = fs::read(second_export.join("assets/selected-region.png")).unwrap();
        let ink_only_docx = fs::read(second_export.join("document.docx")).unwrap();
        let ink_only_pdf = fs::read(second_export.join("document.pdf")).unwrap();
        assert!(ink_only_markdown.contains("ink-only export"));
        assert!(ink_only_markdown.contains("Original selected ink"));
        assert!(!ink_only_markdown.contains(&saved_text));
        assert!(!ink_only_markdown.contains("Projection identity SHA-256"));
        assert!(ink_only_html.contains("ink-only export"));
        assert!(!ink_only_html.contains(&saved_text));
        assert!(ink_only_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(ink_only_docx.starts_with(b"PK\x03\x04"));
        assert!(ink_only_pdf.starts_with(b"%PDF-"));
        for value in &private_values {
            assert!(!ink_only_markdown.contains(value));
            assert!(!ink_only_html.contains(value));
        }
        let private_second_export_path = second_export.to_string_lossy();
        assert!(!ink_only_markdown.contains(private_second_export_path.as_ref()));
        assert!(!ink_only_html.contains(private_second_export_path.as_ref()));

        app.canvas_cursor_client = Some((300.0, 160.0));
        app.handle_canvas_mouse_button(MouseButton::Middle, ElementState::Pressed);
        let pan_before = app.canvas_viewport.pan();
        app.update_canvas_pan_drag((330.0, 180.0));
        assert_ne!(app.canvas_viewport.pan(), pan_before);
        app.handle_canvas_mouse_button(MouseButton::Middle, ElementState::Released);

        app.canvas_scene
            .select_target(Some(target_a.clone()))
            .unwrap();
        for (message_sequence, message_kind) in
            [(1, PointerMessageKind::Down), (2, PointerMessageKind::Up)]
        {
            let mut batch = direct_ui_batch(message_sequence, message_kind, 330, 180);
            batch.samples[0].pointer_flags_raw = match message_kind {
                PointerMessageKind::Down => {
                    windows_sys::Win32::UI::Input::Pointer::POINTER_FLAG_INCONTACT
                        | windows_sys::Win32::UI::Input::Pointer::POINTER_FLAG_DOWN
                }
                PointerMessageKind::Up => windows_sys::Win32::UI::Input::Pointer::POINTER_FLAG_UP,
                _ => 0,
            };
            app.probe_state
                .borrow_mut()
                .record(ProbeRecord::DirectPenHistory(batch));
        }
        app.process_pending_project_capture();
        assert_eq!(app.canvas_scene.selected_targets().unwrap(), vec![target_b]);
        assert_eq!(app.direct_input_tracker.active_stroke_count(), 0);
        assert!(!app.canvas_scene.has_preview_strokes());
        assert!(app.project_writer.is_none());
        app.request_close();
        assert_eq!(app.close_state, CloseState::Draining);
        assert_eq!(capacity_file_sha256(&project_path), journal_hash_before);
        assert_eq!(capacity_file_sha256(&snapshot_path), snapshot_hash_before);
        drop(app);
        assert_eq!(read_journal(&project_path).unwrap().state, canonical.state);
    }

    #[test]
    #[ignore = "guarded hosted Windows ink-only export without a stored provider projection"]
    fn ink_only_export_without_projection_or_provider_publishes_selected_ink() {
        require_native_ui_test_opt_in();
        let test_directory = std::env::temp_dir().join(format!(
            "lassoink-ink-only-export-{}-{}",
            process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&test_directory).unwrap();
        let _test_directory_guard = SenocrExportTempDirectory(test_directory.clone());
        let project_path = test_directory.join("ink-only-project.inkj");
        let journal_id = "ink-only-project";
        let session_id = "ink-only-session";
        let target = direct_target(journal_id, session_id, "ink-only-stroke");
        let mut journal_writer = JournalWriter::create(
            project_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("ink-only-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        journal_writer
            .start_stroke(target.clone(), StrokeViewFrame::default(), 1)
            .unwrap();
        journal_writer
            .append_sample(direct_sample(&target, 1, 120))
            .unwrap();
        journal_writer.commit_stroke(target.clone(), 2).unwrap();
        assert!(
            journal_writer
                .replay_state()
                .recognition_projections
                .is_empty()
        );
        assert!(journal_writer.replay_state().region_corrections.is_empty());
        let initial_state = journal_writer.replay_state().clone();
        let mut scene =
            CanvasScene::from_journal(&initial_state, PROVISIONAL_DIRECT_SOURCE_API).unwrap();
        scene.select_target(Some(target)).unwrap();
        let writer = ProjectWriterHandle::spawn(journal_writer).unwrap();
        let mut app = make_test_app(
            project_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            writer,
            None,
            scene,
            Instant::now(),
        );
        app.client_size = Some((960, 720));
        let export_path = test_directory.join("ink-only-bundle");
        app.export_path_editor
            .insert_text(&export_path.to_string_lossy())
            .unwrap();
        assert!(app.local_convert_provider.is_none());
        assert!(app.provider_worker.is_none());
        app.dispatch_pane_action(CorrectionPaneAction::Export);
        wait_for_app(&mut app, Duration::from_secs(30), |app| {
            app.pending_export.is_none() && app.correction_panel_status.contains("export completed")
        });
        assert!(app.local_convert_provider.is_none());
        assert!(app.provider_worker.is_none());

        let markdown = fs::read_to_string(export_path.join("document.md")).unwrap();
        let html = fs::read_to_string(export_path.join("index.html")).unwrap();
        let png = fs::read(export_path.join("assets/selected-region.png")).unwrap();
        assert!(markdown.contains("ink-only export"));
        assert!(markdown.contains("Binding kind: ink only"));
        assert!(!markdown.contains("Projection identity SHA-256"));
        assert!(!markdown.contains("Provider identity SHA-256"));
        assert!(html.contains("ink-only export"));
        assert!(html.contains("Binding kind"));
        assert!(!html.contains("Projection identity SHA-256"));
        assert!(!html.contains("Provider identity SHA-256"));
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() <= canvas::MAX_CANONICAL_RASTER_PNG_BYTES);

        let (mut prior_session, _, _, _) = scroll_state_correction_session(journal_id);
        prior_session.cancel();
        assert!(!prior_session.is_dirty());
        app.correction_session = Some(prior_session);
        let old_session_export_path = test_directory.join("ink-only-with-prior-session");
        app.export_path_editor =
            CorrectionTextEditor::new(&old_session_export_path.to_string_lossy()).unwrap();
        app.dispatch_pane_action(CorrectionPaneAction::Export);
        assert!(matches!(
            app.pending_export.as_ref().map(|pending| &pending.source),
            Some(PendingExportSource::InkOnly {
                prior_projection: Some(prior)
            }) if prior.projection_id == "pane-scroll-projection"
        ));
        wait_for_app(&mut app, Duration::from_secs(30), |app| {
            app.pending_export.is_none() && app.correction_panel_status.contains("export completed")
        });
        assert!(app.local_convert_provider.is_none());
        assert!(app.provider_worker.is_none());
        let old_session_markdown =
            fs::read_to_string(old_session_export_path.join("document.md")).unwrap();
        assert!(old_session_markdown.contains("Binding kind: ink only"));
        assert!(!old_session_markdown.contains("Projection identity SHA-256"));

        app.finish_project_writer().unwrap();
        let persisted = read_journal(&project_path).unwrap();
        assert!(persisted.state.recognition_projections.is_empty());
        assert!(persisted.state.region_corrections.is_empty());
    }

    fn require_capacity_environment(name: &str, expected: &str) {
        let actual = std::env::var(name)
            .unwrap_or_else(|_| panic!("fixed project capacity proof requires {name}"));
        assert_eq!(
            actual, expected,
            "fixed project capacity guard failed for {name}"
        );
    }

    fn fixed_project_capacity_paths() -> (PathBuf, PathBuf) {
        for (name, expected) in [
            ("CI", "true"),
            ("GITHUB_ACTIONS", "true"),
            ("RUNNER_ENVIRONMENT", "github-hosted"),
            ("RUNNER_OS", "Windows"),
            ("RUNNER_ARCH", "X64"),
            ("GITHUB_REPOSITORY", "Herzchens/LassoInk"),
            ("GITHUB_EVENT_NAME", "pull_request"),
            ("GITHUB_BASE_REF", "main"),
            ("LASSOINK_CAPACITY_HEAD_REPOSITORY", "Herzchens/LassoInk"),
            ("LASSOINK_RUN_PROJECT_CAPACITY_TESTS", "1"),
        ] {
            require_capacity_environment(name, expected);
        }
        let expected_head = std::env::var("LASSOINK_EXPECTED_HEAD_SHA")
            .expect("exact capacity proof head SHA is required");
        let actual_head = std::env::var("LASSOINK_ACTUAL_HEAD_SHA")
            .expect("verified checkout head SHA is required");
        assert_eq!(
            expected_head, actual_head,
            "capacity proof head SHA must match checkout"
        );
        assert_eq!(
            expected_head.len(),
            40,
            "capacity proof head SHA must be full length"
        );
        assert!(expected_head.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let expected_ref =
            std::env::var("LASSOINK_EXPECTED_HEAD_REF").expect("guarded PR head ref is required");
        assert!(!expected_ref.trim().is_empty());
        require_capacity_environment("GITHUB_HEAD_REF", &expected_ref);

        let runner_temp = PathBuf::from(
            std::env::var_os("RUNNER_TEMP").expect("explicit runner temp path is required"),
        );
        assert!(runner_temp.is_absolute());
        let runner_temp = fs::canonicalize(runner_temp).expect("runner temp must exist");
        let fixture = runner_temp.join("lassoink-project-capacity-full-data");
        fs::create_dir(&fixture).expect("fixed capacity fixture directory must be new");
        let proof = PathBuf::from(
            std::env::var_os("LASSOINK_PROJECT_CAPACITY_PROOF_OUT")
                .expect("numeric capacity proof output path is required"),
        );
        assert!(proof.is_absolute());
        assert_eq!(
            proof.file_name().and_then(|name| name.to_str()),
            Some("lassoink-project-capacity-proof.json")
        );
        assert_eq!(
            fs::canonicalize(proof.parent().expect("proof path needs a parent"))
                .expect("proof parent must exist"),
            runner_temp,
            "capacity manifest must be directly under RUNNER_TEMP"
        );
        assert!(
            !proof.exists(),
            "capacity manifest must not overwrite an artifact"
        );
        (fixture, proof)
    }

    fn fixed_capacity_batch(
        message_sequence: u64,
        message_kind: PointerMessageKind,
        pointer_id: u32,
        first_frame_id: u32,
        first_qpc_count: u64,
        sample_count: usize,
    ) -> DirectPenHistoryBatch {
        crate::win32_pointer::synthetic_owned_direct_history_batch(
            message_sequence,
            message_kind,
            pointer_id,
            0xD129,
            0xBEEF,
            first_frame_id,
            first_qpc_count,
            u128::from(message_sequence).saturating_mul(1_000_000),
            sample_count,
        )
    }

    fn wait_for_capacity_capture_ack(
        writer: &mut ProjectWriterHandle,
        batch_id: u64,
        deadline: Instant,
    ) -> ProjectWriterAck {
        loop {
            if let Some(acknowledgement) = writer.drain_acks().into_iter().next() {
                match &acknowledgement {
                    ProjectWriterAck::CaptureCommitted {
                        batch_id: acknowledged,
                        ..
                    }
                    | ProjectWriterAck::CaptureFailed {
                        batch_id: acknowledged,
                        ..
                    } if *acknowledged == batch_id => return acknowledgement,
                    other => panic!("unexpected capacity writer ACK: {other:?}"),
                }
            }
            assert!(
                Instant::now() < deadline,
                "capacity batch ACK deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_for_capacity_snapshot_ack(
        writer: &mut ProjectWriterHandle,
        deadline: Instant,
    ) -> Result<(), String> {
        loop {
            if let Some(acknowledgement) = writer.drain_acks().into_iter().next() {
                match acknowledgement {
                    ProjectWriterAck::SnapshotWritten(result) => return result,
                    other => panic!("unexpected capacity snapshot ACK: {other:?}"),
                }
            }
            assert!(
                Instant::now() < deadline,
                "capacity snapshot ACK deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn capacity_writer_file_sha256(writer: &mut ProjectWriterHandle, deadline: Instant) -> String {
        writer
            .try_hash_journal_for_capacity_proof()
            .expect("writer must accept a read-only SHA-256 query");
        loop {
            if let Some(acknowledgement) = writer.drain_acks().into_iter().next() {
                return match acknowledgement {
                    ProjectWriterAck::CapacityFileHash(Ok(hash)) => hash,
                    ProjectWriterAck::CapacityFileHash(Err(error)) => {
                        panic!("locked synthetic journal hash failed: {error}")
                    }
                    other => panic!("unexpected capacity hash ACK: {other:?}"),
                };
            }
            assert!(
                Instant::now() < deadline,
                "capacity journal hash ACK deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn capacity_writer_journal_read(
        writer: &mut ProjectWriterHandle,
        deadline: Instant,
    ) -> JournalReadResult {
        writer
            .try_read_journal_for_capacity_proof()
            .expect("writer must accept a read-only journal replay query");
        loop {
            if let Some(acknowledgement) = writer.drain_acks().into_iter().next() {
                return match acknowledgement {
                    ProjectWriterAck::CapacityJournalRead(Ok(journal)) => *journal,
                    ProjectWriterAck::CapacityJournalRead(Err(error)) => {
                        panic!("locked synthetic journal replay failed: {error}")
                    }
                    other => panic!("unexpected capacity journal read ACK: {other:?}"),
                };
            }
            assert!(
                Instant::now() < deadline,
                "capacity journal read ACK deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn capacity_writer_snapshot_replay(
        writer: &mut ProjectWriterHandle,
        snapshot_path: PathBuf,
        deadline: Instant,
    ) -> SnapshotReplayResult {
        writer
            .try_load_snapshot_for_capacity_proof(snapshot_path)
            .expect("writer must accept a read-only snapshot replay query");
        loop {
            if let Some(acknowledgement) = writer.drain_acks().into_iter().next() {
                return match acknowledgement {
                    ProjectWriterAck::CapacitySnapshotRead(Ok(snapshot)) => *snapshot,
                    ProjectWriterAck::CapacitySnapshotRead(Err(error)) => {
                        panic!("locked snapshot-plus-tail replay failed: {error}")
                    }
                    other => panic!("unexpected capacity snapshot replay ACK: {other:?}"),
                };
            }
            assert!(
                Instant::now() < deadline,
                "capacity snapshot replay ACK deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn is_snapshot_byte_cap_error(error: &str) -> bool {
        error.contains("snapshot") && error.contains("byte cap")
    }

    fn finish_capacity_writer(
        writer: &mut ProjectWriterHandle,
        incomplete_reason: Option<String>,
        deadline: Instant,
    ) -> Result<(), String> {
        writer
            .try_start_finish(99_000_000, incomplete_reason)
            .expect("bounded capacity writer must accept explicit Finish");
        let mut finish_ack = None;
        loop {
            for acknowledgement in writer.drain_acks() {
                match acknowledgement {
                    ProjectWriterAck::Finished(result) => finish_ack = Some(result),
                    other => panic!("unexpected ACK before capacity writer Finish: {other:?}"),
                }
            }
            if let Some(joined) = writer.join_if_finished() {
                let finished =
                    finish_ack.expect("capacity writer exited without a real Finished ACK");
                return finished.and(joined);
            }
            assert!(
                Instant::now() < deadline,
                "capacity writer Finish deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn capacity_file_sha256(path: &std::path::Path) -> String {
        let mut file = fs::File::open(path).expect("synthetic journal must be readable");
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file
                .read(&mut buffer)
                .expect("synthetic journal read failed");
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        let digest: [u8; 32] = hash.finalize().into();
        crate::export::hex_sha256(&digest).expect("format synthetic journal SHA-256")
    }

    fn capacity_line_statistics(path: &std::path::Path) -> (usize, usize, usize, usize, usize) {
        let mut reader = BufReader::new(fs::File::open(path).expect("synthetic journal must open"));
        let mut line = Vec::new();
        assert!(reader.read_until(b'\n', &mut line).unwrap() > 0);
        let header_bytes = line.len();
        let mut sizes = Vec::new();
        loop {
            line.clear();
            let count = reader.read_until(b'\n', &mut line).unwrap();
            if count == 0 {
                break;
            }
            sizes.push(count);
        }
        assert!(!sizes.is_empty());
        sizes.sort_unstable();
        let p95_index = (sizes.len() * 95).div_ceil(100).saturating_sub(1);
        (
            header_bytes,
            sizes[0],
            sizes[sizes.len() / 2],
            sizes[p95_index],
            *sizes.last().unwrap(),
        )
    }

    fn verify_near_byte_startup_falls_back_without_a_partial_epoch(
        fixture_root: &std::path::Path,
    ) -> (u64, u64, usize, u64, u64, u64) {
        let journal_path = fixture_root.join("readonly-startup-near-byte.inkj");
        let session_id = "near-byte-startup-source";
        let fixture_header = JournalHeader {
            journal_id: "synthetic-near-byte-startup".to_owned(),
            session_id: session_id.to_owned(),
            config_id: Some("synthetic-near-byte-config".to_owned()),
            device_model_declared: None,
            tilt_supported_declared: Some(false),
        };
        drop(
            JournalWriter::create(journal_path.clone(), fixture_header)
                .expect("near-byte startup fixture journal must be new"),
        );
        let filler_value = "f".repeat(MAX_JOURNAL_TEXT_BYTES);
        let checkpoint_target = journal::MAX_JOURNAL_BYTES * 7 / 8;
        let mut filler_rows = 0usize;
        let mut prefix_bytes = fs::metadata(&journal_path).unwrap().len();
        let output = fs::OpenOptions::new()
            .append(true)
            .open(&journal_path)
            .expect("near-byte fixture journal must reopen for fixed synthetic rows");
        let mut output = std::io::BufWriter::new(output);
        while prefix_bytes < checkpoint_target {
            let metadata = JournalMetadata {
                scope: MetadataScope::Session,
                scope_id: session_id.to_owned(),
                source_api: None,
                device_id: None,
                key: format!("near-byte-filler-{filler_rows:05}"),
                value: filler_value.clone(),
                provenance: "fixed synthetic startup preflight fixture".to_owned(),
                app_arrival_elapsed_ns: u128::from(filler_rows as u64),
            };
            let record = JournalRecord {
                sequence: filler_rows as u64 + 1,
                app_epoch_id: session_id.to_owned(),
                event: JournalEvent::Metadata(metadata),
            };
            let line = journal::encode_record_for_capacity_proof(&record)
                .expect("production metadata serializer must encode near-byte fixture rows");
            assert!(line.len() <= journal::MAX_JOURNAL_LINE_BYTES);
            prefix_bytes = prefix_bytes.saturating_add(line.len() as u64);
            output
                .write_all(&line)
                .expect("bounded synthetic near-byte metadata row must write");
            filler_rows = filler_rows.saturating_add(1);
            assert!(filler_rows < journal::MAX_JOURNAL_RECORDS / 2);
        }
        output.flush().unwrap();
        output.get_ref().sync_all().unwrap();
        drop(output);
        assert_eq!(fs::metadata(&journal_path).unwrap().len(), prefix_bytes);
        assert!(prefix_bytes >= checkpoint_target);
        assert!(
            prefix_bytes
                <= checkpoint_target.saturating_add(journal::MAX_JOURNAL_LINE_BYTES as u64)
        );
        let prefix_sha256 = capacity_file_sha256(&journal_path);
        let snapshot_path = journal::default_snapshot_path(&journal_path);
        assert!(!snapshot_path.exists());

        let candidate = journal::JournalOpenCandidate::open(journal_path.clone())
            .expect("near-byte prefix must parse under its owned exclusive lease");
        let startup_session_id = "near-byte-startup-candidate";
        let metadata_value = "s".repeat(MAX_JOURNAL_TEXT_BYTES);
        let slack_bytes = journal::MAX_JOURNAL_BYTES.saturating_sub(prefix_bytes);
        let metadata_count = usize::try_from(
            slack_bytes / u64::try_from(MAX_JOURNAL_TEXT_BYTES).unwrap_or(u64::MAX) + 2,
        )
        .expect("synthetic startup row count fits usize");
        let metadata = (0..metadata_count)
            .map(|index| JournalMetadata {
                scope: MetadataScope::Session,
                scope_id: startup_session_id.to_owned(),
                source_api: None,
                device_id: None,
                key: format!("startup-value-{index:05}"),
                value: metadata_value.clone(),
                provenance: "fixed synthetic startup preflight fixture".to_owned(),
                app_arrival_elapsed_ns: 0,
            })
            .collect::<Vec<_>>();
        let startup = StartupSessionBatch {
            session_id: startup_session_id.to_owned(),
            started_at_unix_ns: 1_800_000_000_000_000_000,
            config_id: Some("synthetic-near-byte-startup".to_owned()),
            provenance: "fixed synthetic near-byte startup batch".to_owned(),
            metadata,
            preflight_only_metadata: startup_canvas_origin_reservations(startup_session_id),
        };
        let fitting_prefix = StartupSessionBatch {
            session_id: startup.session_id.clone(),
            started_at_unix_ns: startup.started_at_unix_ns,
            config_id: startup.config_id.clone(),
            provenance: startup.provenance.clone(),
            metadata: startup.metadata[..10].to_vec(),
            preflight_only_metadata: startup.preflight_only_metadata.clone(),
        };
        candidate
            .preflight_startup_batch_for_test(&fitting_prefix)
            .expect("the first startup rows fit the synthetic near-byte prefix");
        let preflight_error = candidate
            .preflight_startup_batch_for_test(&startup)
            .expect_err("the complete startup batch must exceed the remaining byte capacity");
        assert_eq!(
            preflight_error.storage_limit,
            Some(JournalStorageLimit::FileBytes)
        );

        let mode = candidate
            .start_current_schema(&snapshot_path, startup)
            .expect("capacity preflight must produce a verified read-only project");
        let ProjectStartupMode::ReadOnly(readonly) = mode else {
            panic!("partial startup fit must select read-only mode before any row is written")
        };
        assert_eq!(
            readonly.reason,
            journal::ReadOnlyProjectReason::StorageCapacity(JournalStorageLimit::FileBytes)
        );
        assert_eq!(readonly.valid_prefix_bytes, prefix_bytes);
        let last_sequence = readonly.state.last_sequence;
        assert_eq!(last_sequence, filler_rows as u64);
        assert!(!readonly.state.has_session_id("near-byte-startup-candidate"));
        drop(readonly);
        assert_eq!(capacity_file_sha256(&journal_path), prefix_sha256);
        assert!(!snapshot_path.exists());
        assert_eq!(fs::metadata(&journal_path).unwrap().len(), prefix_bytes);

        let writable_candidate = journal::JournalOpenCandidate::open(journal_path.clone())
            .expect("same near-byte prefix must reopen under an exclusive lease");
        let writable_mode = writable_candidate
            .start_current_schema(&snapshot_path, fitting_prefix)
            .expect("smaller complete startup batch must fit the remaining byte capacity");
        let ProjectStartupMode::Writable {
            mut writer,
            path: writable_path,
        } = writable_mode
        else {
            panic!("complete smaller startup batch must remain writable")
        };
        assert_eq!(writable_path, journal_path);
        assert_eq!(writer.replay_state().last_sequence, last_sequence + 11);
        for origin_metadata in startup_canvas_origin_metadata(
            "near-byte-startup-candidate",
            CanvasOrigin {
                x_screen_px: 120,
                y_screen_px: 240,
            },
            123,
        ) {
            writer
                .append_metadata(origin_metadata)
                .expect("reserved actual origin rows must fit after the startup batch");
        }
        assert_eq!(writer.replay_state().last_sequence, last_sequence + 13);
        writer.flush().unwrap();
        drop(writer);
        let writable_state = read_journal(&journal_path).unwrap();
        assert!(
            writable_state
                .state
                .has_session_id("near-byte-startup-candidate")
        );
        assert_eq!(
            writable_state
                .state
                .metadata_history
                .iter()
                .filter(|entry| entry.metadata.scope_id == "near-byte-startup-candidate")
                .count(),
            12
        );
        assert!(writable_state.state.metadata_history.iter().any(|entry| {
            entry.metadata.key == "canvas-origin-x-screen-px" && entry.metadata.value == "120"
        }));
        assert!(writable_state.state.metadata_history.iter().any(|entry| {
            entry.metadata.key == "canvas-origin-y-screen-px" && entry.metadata.value == "240"
        }));
        assert!(fs::metadata(&journal_path).unwrap().len() <= journal::MAX_JOURNAL_BYTES);
        drop(writable_state);
        let near_byte_startup_prefix_bytes = prefix_bytes;

        let origin_session_id = "origin-boundary-startup";
        let origin_startup_metadata = vec![JournalMetadata {
            scope: MetadataScope::Session,
            scope_id: origin_session_id.to_owned(),
            source_api: None,
            device_id: None,
            key: "origin-boundary-startup-row".to_owned(),
            value: "fits before the reserved origin rows".to_owned(),
            provenance: "fixed synthetic origin reservation fixture".to_owned(),
            app_arrival_elapsed_ns: 0,
        }];
        let origin_startup_without_reservation = StartupSessionBatch {
            session_id: origin_session_id.to_owned(),
            started_at_unix_ns: 1_800_000_000_000_000_000,
            config_id: Some("origin-boundary-config".to_owned()),
            provenance: "fixed synthetic origin reservation fixture".to_owned(),
            metadata: origin_startup_metadata.clone(),
            preflight_only_metadata: Vec::new(),
        };
        let origin_startup_with_reservation = StartupSessionBatch {
            preflight_only_metadata: startup_canvas_origin_reservations(origin_session_id),
            ..StartupSessionBatch {
                session_id: origin_startup_without_reservation.session_id.clone(),
                started_at_unix_ns: origin_startup_without_reservation.started_at_unix_ns,
                config_id: origin_startup_without_reservation.config_id.clone(),
                provenance: origin_startup_without_reservation.provenance.clone(),
                metadata: origin_startup_metadata,
                preflight_only_metadata: Vec::new(),
            }
        };
        assert_eq!(
            origin_startup_with_reservation
                .preflight_only_metadata
                .len(),
            2
        );
        let state_before_origin_boundary = read_journal(&journal_path).unwrap().state;
        let origin_sizing_candidate = journal::JournalOpenCandidate::open(journal_path.clone())
            .expect("near-cap origin reservation prefix must hold an exclusive lease");
        let startup_without_origin_bytes = origin_sizing_candidate
            .startup_batch_encoded_bytes_for_test(&origin_startup_without_reservation)
            .expect("actual startup epoch and metadata must serialize under the line cap");
        let startup_with_origin_bytes = origin_sizing_candidate
            .startup_batch_encoded_bytes_for_test(&origin_startup_with_reservation)
            .expect("origin reservations must serialize under the line cap");
        let origin_reservation_bytes =
            startup_with_origin_bytes.saturating_sub(startup_without_origin_bytes);
        assert!(origin_reservation_bytes > 0);
        let origin_boundary_target_bytes = journal::MAX_JOURNAL_BYTES
            .saturating_sub(startup_with_origin_bytes)
            .saturating_add(1);
        let mut prefix_bytes = fs::metadata(&journal_path).unwrap().len();
        assert!(prefix_bytes < origin_boundary_target_bytes);
        let filler_session_id = state_before_origin_boundary.current_session_id.clone();
        let mut next_sequence = state_before_origin_boundary.last_sequence + 1;
        drop(state_before_origin_boundary);
        drop(origin_sizing_candidate);

        let origin_filler_value = "o".repeat(MAX_JOURNAL_TEXT_BYTES);
        let encode_origin_filler = |sequence: u64, value: String| {
            let metadata = JournalMetadata {
                scope: MetadataScope::Session,
                scope_id: filler_session_id.clone(),
                source_api: None,
                device_id: None,
                key: format!("origin-boundary-filler-{sequence:06}"),
                value,
                provenance: "fixed synthetic origin reservation filler".to_owned(),
                app_arrival_elapsed_ns: 0,
            };
            journal::encode_record_for_capacity_proof(&JournalRecord {
                sequence,
                app_epoch_id: filler_session_id.clone(),
                event: JournalEvent::Metadata(metadata),
            })
            .expect("production encoder must serialize fixed origin-boundary filler")
        };
        let output = fs::OpenOptions::new()
            .append(true)
            .open(&journal_path)
            .expect("origin-boundary prefix must reopen for bounded synthetic filler");
        let mut output = std::io::BufWriter::new(output);
        let mut origin_filler_records = 0usize;
        loop {
            assert!(next_sequence < journal::MAX_JOURNAL_RECORDS as u64);
            let full_line = encode_origin_filler(next_sequence, origin_filler_value.clone());
            let empty_line = encode_origin_filler(next_sequence, String::new());
            assert!(full_line.len() <= journal::MAX_JOURNAL_LINE_BYTES);
            let remaining_bytes = origin_boundary_target_bytes.saturating_sub(prefix_bytes);
            if remaining_bytes >= full_line.len() as u64 {
                let bytes_after_full = remaining_bytes - full_line.len() as u64;
                if bytes_after_full == 0 {
                    output.write_all(&full_line).unwrap();
                    origin_filler_records = origin_filler_records.saturating_add(1);
                    break;
                }
                let next_empty_line =
                    encode_origin_filler(next_sequence.saturating_add(1), String::new());
                if bytes_after_full >= next_empty_line.len() as u64 {
                    output.write_all(&full_line).unwrap();
                    prefix_bytes = prefix_bytes.saturating_add(full_line.len() as u64);
                    origin_filler_records = origin_filler_records.saturating_add(1);
                    next_sequence = next_sequence.saturating_add(1);
                    continue;
                }

                let shorten_by = usize::try_from(next_empty_line.len() as u64 - bytes_after_full)
                    .expect("origin-boundary adjustment must fit usize");
                assert!(shorten_by <= MAX_JOURNAL_TEXT_BYTES);
                let shortened_line = encode_origin_filler(
                    next_sequence,
                    "o".repeat(MAX_JOURNAL_TEXT_BYTES - shorten_by),
                );
                assert_eq!(
                    shortened_line.len() + next_empty_line.len(),
                    usize::try_from(remaining_bytes).unwrap()
                );
                output.write_all(&shortened_line).unwrap();
                output.write_all(&next_empty_line).unwrap();
                origin_filler_records = origin_filler_records.saturating_add(2);
                break;
            }

            assert!(remaining_bytes >= empty_line.len() as u64);
            let final_value_bytes =
                usize::try_from(remaining_bytes - empty_line.len() as u64).unwrap();
            assert!(final_value_bytes <= MAX_JOURNAL_TEXT_BYTES);
            let final_line = encode_origin_filler(next_sequence, "o".repeat(final_value_bytes));
            assert_eq!(final_line.len() as u64, remaining_bytes);
            output.write_all(&final_line).unwrap();
            origin_filler_records = origin_filler_records.saturating_add(1);
            break;
        }
        output.flush().unwrap();
        output.get_ref().sync_all().unwrap();
        drop(output);
        assert_eq!(
            fs::metadata(&journal_path).unwrap().len(),
            origin_boundary_target_bytes
        );
        assert!(origin_filler_records > 0);
        let origin_boundary_hash = capacity_file_sha256(&journal_path);
        let origin_boundary_state = read_journal(&journal_path).unwrap().state;

        let origin_candidate = journal::JournalOpenCandidate::open(journal_path.clone())
            .expect("origin-boundary prefix must parse under its owned exclusive lease");
        assert_eq!(
            origin_candidate
                .startup_batch_encoded_bytes_for_test(&origin_startup_without_reservation)
                .unwrap(),
            startup_without_origin_bytes
        );
        assert_eq!(
            origin_candidate
                .startup_batch_encoded_bytes_for_test(&origin_startup_with_reservation)
                .unwrap(),
            startup_with_origin_bytes
        );
        assert!(
            origin_boundary_target_bytes.saturating_add(startup_without_origin_bytes)
                <= journal::MAX_JOURNAL_BYTES,
            "startup batch without the resumed origin rows must fit"
        );
        assert!(
            origin_boundary_target_bytes.saturating_add(startup_with_origin_bytes)
                > journal::MAX_JOURNAL_BYTES,
            "reserved resumed-origin rows must exceed the remaining byte capacity"
        );
        origin_candidate
            .preflight_startup_batch_for_test(&origin_startup_without_reservation)
            .expect("session startup batch alone must fit the origin-boundary prefix");
        let origin_error = origin_candidate
            .preflight_startup_batch_for_test(&origin_startup_with_reservation)
            .expect_err("startup plus both reserved origin rows must not fit");
        assert_eq!(
            origin_error.storage_limit,
            Some(JournalStorageLimit::FileBytes)
        );
        let readonly_mode = origin_candidate
            .start_current_schema(&snapshot_path, origin_startup_with_reservation)
            .expect("origin reservation overflow must open a read-only project");
        let ProjectStartupMode::ReadOnly(origin_readonly) = readonly_mode else {
            panic!("startup origin reservation overflow must not write any startup rows")
        };
        assert_eq!(
            origin_readonly.reason,
            journal::ReadOnlyProjectReason::StorageCapacity(JournalStorageLimit::FileBytes)
        );
        assert_eq!(origin_readonly.state.as_ref(), &origin_boundary_state);
        let origin_boundary_records = origin_readonly.state.last_sequence;
        assert!(!origin_readonly.state.has_session_id(origin_session_id));
        drop(origin_readonly);
        assert_eq!(capacity_file_sha256(&journal_path), origin_boundary_hash);
        drop(origin_boundary_state);
        (
            near_byte_startup_prefix_bytes,
            last_sequence,
            metadata_count,
            origin_boundary_target_bytes,
            origin_reservation_bytes,
            origin_boundary_records,
        )
    }

    fn capacity_percentile(values: &mut [f64], percentile: usize) -> f64 {
        assert!(!values.is_empty());
        values.sort_by(f64::total_cmp);
        let index = (values.len() * percentile).div_ceil(100).saturating_sub(1);
        values[index]
    }

    fn current_process_peak_working_set_bytes() -> Option<u64> {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::{
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetCurrentProcess,
        };

        let counter_size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).ok()?;
        // SAFETY: PROCESS_MEMORY_COUNTERS is a repr(C) POD Win32 output buffer.
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { zeroed() };
        counters.cb = counter_size;
        // SAFETY: GetCurrentProcess returns a non-owning process pseudo-handle;
        // counters is a size-matched writable PROCESS_MEMORY_COUNTERS buffer.
        if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counter_size) } == 0 {
            None
        } else {
            u64::try_from(counters.PeakWorkingSetSize).ok()
        }
    }

    // Keep the emitted Direct batch inputs explicit at the converter boundary.
    #[allow(clippy::too_many_arguments)]
    fn capacity_capture_events(
        tracker: &mut CanvasInputTracker,
        journal_id: &str,
        session_id: &str,
        message_sequence: u64,
        message_kind: PointerMessageKind,
        first_frame_id: u32,
        first_qpc_count: u64,
        sample_count: usize,
    ) -> Vec<DirectCaptureEvent> {
        let batch = fixed_capacity_batch(
            message_sequence,
            message_kind,
            29,
            first_frame_id,
            first_qpc_count,
            sample_count,
        );
        let events = tracker
            .direct_batch_to_events(
                &batch,
                journal_id,
                session_id,
                Some("f4-synthetic-config"),
                StrokeViewFrame::default(),
            )
            .expect("fixed synthetic direct history must convert to owned capture events");
        assert_eq!(direct_capture_sample_count(&events), sample_count);
        for event in &events {
            if let DirectCaptureEvent::PhysicalSample(sample) = event {
                assert_eq!(sample.raw_payload.len(), 159);
            }
        }
        events
    }

    fn submit_capacity_capture_batch(
        writer: &mut ProjectWriterHandle,
        batch_id: u64,
        events: Vec<DirectCaptureEvent>,
    ) -> (ProjectWriterAck, f64) {
        let started = Instant::now();
        writer
            .try_capture_batch(batch_id, events)
            .expect("fixed capacity batch must fit the drained writer queue");
        let acknowledgement =
            wait_for_capacity_capture_ack(writer, batch_id, started + Duration::from_secs(120));
        (acknowledgement, started.elapsed().as_secs_f64() * 1000.0)
    }

    struct CapacityHistoryEmitter<'a> {
        writer: &'a mut ProjectWriterHandle,
        tracker: CanvasInputTracker,
        journal_id: String,
        session_id: String,
        next_batch_id: u64,
        next_message_sequence: u64,
        next_frame_id: u32,
        next_qpc_count: u64,
        attempted_frames: u64,
    }

    impl<'a> CapacityHistoryEmitter<'a> {
        fn new(writer: &'a mut ProjectWriterHandle, journal_id: &str, session_id: &str) -> Self {
            Self {
                writer,
                tracker: CanvasInputTracker::default(),
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                next_batch_id: 1,
                next_message_sequence: 1,
                next_frame_id: 1000,
                next_qpc_count: 10_000_000,
                attempted_frames: 0,
            }
        }

        fn make_events(
            &mut self,
            message_kind: PointerMessageKind,
            sample_count: usize,
        ) -> (u64, Vec<DirectCaptureEvent>) {
            let batch_id = self.next_batch_id;
            let events = capacity_capture_events(
                &mut self.tracker,
                &self.journal_id,
                &self.session_id,
                self.next_message_sequence,
                message_kind,
                self.next_frame_id,
                self.next_qpc_count,
                sample_count,
            );
            self.next_batch_id = self.next_batch_id.saturating_add(1);
            self.next_message_sequence = self.next_message_sequence.saturating_add(1);
            self.next_frame_id = self.next_frame_id.wrapping_add(sample_count as u32);
            self.next_qpc_count = self.next_qpc_count.saturating_add(sample_count as u64);
            self.attempted_frames = self.attempted_frames.saturating_add(sample_count as u64);
            (batch_id, events)
        }

        fn submit(
            &mut self,
            batch_id: u64,
            events: Vec<DirectCaptureEvent>,
        ) -> (ProjectWriterAck, f64) {
            submit_capacity_capture_batch(self.writer, batch_id, events)
        }

        fn send(
            &mut self,
            message_kind: PointerMessageKind,
            sample_count: usize,
        ) -> (u64, ProjectWriterAck, f64) {
            let (batch_id, events) = self.make_events(message_kind, sample_count);
            let (acknowledgement, latency_ms) = self.submit(batch_id, events);
            (batch_id, acknowledgement, latency_ms)
        }
    }

    // Each accumulator is an independently reported proof metric.
    #[allow(clippy::too_many_arguments)]
    fn account_capacity_records(
        records: &[JournalRecord],
        record_count: &mut u64,
        sample_count: &mut u64,
        raw_payload_bytes: &mut u64,
        strokes_started: &mut u64,
        strokes_committed: &mut u64,
        last_source_sequence: &mut u64,
        last_native_qpc: &mut u64,
        last_message_sequence: &mut u64,
        last_app_arrival_ns: &mut u128,
        serialized_sample_sha256: &mut Sha256,
    ) {
        for record in records {
            assert_eq!(record.sequence, (*record_count).saturating_add(1));
            *record_count = record.sequence;
            match &record.event {
                JournalEvent::StrokeStarted { .. } => {
                    *strokes_started += 1;
                }
                JournalEvent::PhysicalSample(sample) => {
                    assert_eq!(sample.session_id, PANE_SCROLL_SESSION_ID);
                    assert_eq!(sample.source_api, PROVISIONAL_DIRECT_SOURCE_API);
                    assert_eq!(
                        sample.source_device_id.as_deref(),
                        Some("session-scoped-handle-D129")
                    );
                    assert_eq!(sample.pointer_id, Some(29));
                    assert_eq!(sample.config_id.as_deref(), Some("f4-synthetic-config"));
                    assert!(sample.source_sequence > *last_source_sequence);
                    *last_source_sequence = sample.source_sequence;
                    let message_sequence = u64::from_le_bytes(
                        sample.raw_payload[112..120]
                            .try_into()
                            .expect("DWP3 message sequence field width is fixed"),
                    );
                    assert!(message_sequence >= *last_message_sequence);
                    *last_message_sequence = message_sequence;
                    assert!(sample.app_arrival_elapsed_ns >= *last_app_arrival_ns);
                    *last_app_arrival_ns = sample.app_arrival_elapsed_ns;
                    let qpc = sample
                        .native_timestamp
                        .as_ref()
                        .expect("synthetic direct sample keeps QPC")
                        .count_raw;
                    assert!(qpc > *last_native_qpc);
                    *last_native_qpc = qpc;
                    let timestamp = sample.native_timestamp.as_ref().unwrap();
                    assert_eq!(
                        timestamp.clock_domain,
                        "POINTER_INFO.PerformanceCount/QPC at OS message receipt"
                    );
                    assert_eq!(timestamp.units, "QPC ticks");
                    assert_eq!(timestamp.frequency_hz, Some(10_000_000));
                    let pressure = sample
                        .pressure
                        .as_ref()
                        .expect("pressure mask is synthetic-valid");
                    assert_eq!(pressure.representation, "POINTER_PEN_INFO.pressure");
                    assert_eq!(pressure.units, "Windows-normalized-raw-units");
                    assert_eq!(pressure.value_raw, 512);
                    assert_eq!(pressure.mask_raw, Some(1));
                    assert_eq!(pressure.minimum_raw, Some(0));
                    assert_eq!(pressure.maximum_raw, Some(1024));
                    assert_eq!(sample.button_state_raw, None);
                    assert_eq!(sample.tilt_x_raw, None);
                    assert_eq!(sample.tilt_y_raw, None);
                    assert_eq!(sample.rotation_raw, None);
                    assert_eq!(sample.raw_payload.len(), 159);
                    assert_eq!(&sample.raw_payload[..4], b"DWP3");
                    let encoded_frame_id = u32::from_le_bytes(
                        sample.raw_payload[20..24]
                            .try_into()
                            .expect("DWP3 frame ID field width is fixed"),
                    );
                    assert_eq!(u64::from(encoded_frame_id), sample.source_sequence);
                    let encoded_qpc = u64::from_le_bytes(
                        sample.raw_payload[64..72]
                            .try_into()
                            .expect("DWP3 QPC field width is fixed"),
                    );
                    assert_eq!(encoded_qpc, qpc);
                    let position = sample.position.as_ref().unwrap();
                    assert_eq!(
                        position.x_raw,
                        i64::from(i32::from_le_bytes(
                            sample.raw_payload[48..52]
                                .try_into()
                                .expect("DWP3 x field width is fixed"),
                        ))
                    );
                    assert_eq!(
                        position.y_raw,
                        i64::from(i32::from_le_bytes(
                            sample.raw_payload[52..56]
                                .try_into()
                                .expect("DWP3 y field width is fixed"),
                        ))
                    );
                    assert_eq!(
                        u64::from(u32::from_le_bytes(
                            sample.raw_payload[96..100]
                                .try_into()
                                .expect("DWP3 pressure field width is fixed"),
                        )),
                        pressure.value_raw
                    );
                    serialized_sample_sha256.update(
                        journal::encode_record_for_capacity_proof(record).expect(
                            "ACK sample must serialize with the production journal encoder",
                        ),
                    );
                    *sample_count += 1;
                    *raw_payload_bytes += sample.raw_payload.len() as u64;
                }
                JournalEvent::EditAction {
                    command: EditCommand::StrokeVisibility { visible: true, .. },
                    ..
                } => {
                    *strokes_committed += 1;
                }
                _ => {}
            }
        }
    }

    fn assert_capacity_history_indices(
        records: &[JournalRecord],
        expected_samples: usize,
        complete_history: bool,
    ) {
        let mut current_message_sequence = None;
        let mut expected_chronological_index = 0u32;
        let mut current_history_count = 0u32;
        let mut samples_seen = 0usize;
        for record in records {
            let JournalEvent::PhysicalSample(sample) = &record.event else {
                continue;
            };
            let raw = &sample.raw_payload;
            assert_eq!(&raw[..4], b"DWP3");
            let history_index = u32::from_le_bytes(raw[4..8].try_into().unwrap());
            let chronological_index = u32::from_le_bytes(raw[8..12].try_into().unwrap());
            let history_count = u32::from_le_bytes(raw[76..80].try_into().unwrap());
            let message_sequence = u64::from_le_bytes(raw[112..120].try_into().unwrap());
            let message_id = u32::from_le_bytes(raw[120..124].try_into().unwrap());
            let batch_history_count = u32::from_le_bytes(raw[146..150].try_into().unwrap());
            assert!(matches!(
                message_id,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_POINTERDOWN
                    | windows_sys::Win32::UI::WindowsAndMessaging::WM_POINTERUPDATE
                    | windows_sys::Win32::UI::WindowsAndMessaging::WM_POINTERUP
            ));
            assert_eq!(history_count, batch_history_count);
            assert!(history_count > 0);
            assert_eq!(history_index + chronological_index, history_count - 1);
            if current_message_sequence != Some(message_sequence) {
                if current_message_sequence.is_some() {
                    assert_eq!(expected_chronological_index, current_history_count);
                }
                current_message_sequence = Some(message_sequence);
                expected_chronological_index = 0;
                current_history_count = history_count;
            }
            assert_eq!(history_count, current_history_count);
            assert_eq!(chronological_index, expected_chronological_index);
            expected_chronological_index += 1;
            samples_seen += 1;
        }
        assert_eq!(samples_seen, expected_samples);
        if complete_history && samples_seen > 0 {
            assert_eq!(expected_chronological_index, current_history_count);
        }
    }

    fn update_capacity_checkpoints(
        journal_path: &std::path::Path,
        started: Instant,
        record_count: u64,
        targets: &[u64],
        next_target: &mut usize,
        checkpoints: &mut Vec<Vec<u64>>,
    ) {
        while *next_target < targets.len() && record_count >= targets[*next_target] {
            let bytes = fs::metadata(journal_path)
                .expect("capacity checkpoint journal metadata must be readable")
                .len();
            checkpoints.push(vec![
                record_count,
                bytes,
                started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            ]);
            *next_target += 1;
        }
    }

    fn update_byte_capacity_checkpoints(
        journal_path: &std::path::Path,
        started: Instant,
        record_count: u64,
        targets: &[u64],
        next_target: &mut usize,
        checkpoints: &mut Vec<Vec<u64>>,
    ) {
        let bytes = fs::metadata(journal_path)
            .expect("byte-cap checkpoint journal metadata must be readable")
            .len();
        while *next_target < targets.len() && bytes >= targets[*next_target] {
            checkpoints.push(vec![
                record_count,
                bytes,
                started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            ]);
            *next_target += 1;
        }
    }

    fn apply_worst_case_payload(events: &mut [DirectCaptureEvent]) {
        for event in events {
            if let DirectCaptureEvent::PhysicalSample(sample) = event {
                let seed = sample.source_sequence as u8;
                let mut payload = Vec::with_capacity(journal::MAX_RAW_PAYLOAD_BYTES);
                for index in 0..journal::MAX_RAW_PAYLOAD_BYTES {
                    payload.push(seed.wrapping_add(index as u8));
                }
                sample.raw_payload = payload;
                assert_eq!(sample.raw_payload.len(), journal::MAX_RAW_PAYLOAD_BYTES);
            }
        }
    }

    fn wait_for_app_capacity_recovery(app: &mut ProbeApp, deadline: Instant) {
        loop {
            app.drain_project_writer_acks();
            if app.project_capacity_recovery.is_some() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "app did not enter cap recovery after ACK"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn complete_test_capacity_close(app: &mut ProbeApp, deadline: Instant) {
        assert_eq!(app.close_state, CloseState::Draining);
        let finalization_reason = app.project_finalization_reason();
        let arrival_ns = app.app_clock_origin.elapsed().as_nanos();
        app.project_writer
            .as_mut()
            .expect("confirmed close retains the project writer")
            .try_start_finish(arrival_ns, finalization_reason)
            .expect("confirmed close must enqueue a real Finish command");
        app.close_state = CloseState::FinishingProject;
        let joined = loop {
            app.drain_project_writer_acks();
            if let Some(joined) = app
                .project_writer
                .as_mut()
                .and_then(ProjectWriterHandle::join_if_finished)
            {
                break joined;
            }
            assert!(
                Instant::now() < deadline,
                "confirmed close Finish deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        app.drain_project_writer_acks();
        app.complete_async_project_close(joined);
    }

    #[test]
    #[ignore = "full synthetic direct-input project capacity proof; run only on guarded hosted Windows"]
    fn practical_direct_project_capacity_hosted_windows() {
        const PROOF_DEADLINE: Duration = Duration::from_secs(25 * 60);
        const PROCESS_MEMORY_BUDGET_BYTES: u64 = 4 * 1024 * 1024 * 1024;

        let proof_started = Instant::now();
        let proof_deadline = proof_started + PROOF_DEADLINE;
        let (fixture_root, proof_path) = fixed_project_capacity_paths();
        let _cleanup = SenocrExportTempDirectory(fixture_root.clone());
        let journal_id = "synthetic-capacity-direct-v2";
        let session_id = PANE_SCROLL_SESSION_ID;
        let journal_path = fixture_root.join("direct-record-cap.inkj");
        let snapshot_path = default_snapshot_path(&journal_path);
        let journal_writer = JournalWriter::create(
            journal_path.clone(),
            JournalHeader {
                journal_id: journal_id.to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .expect("synthetic direct journal must be new");
        let mut writer = ProjectWriterHandle::spawn(journal_writer)
            .expect("synthetic direct project writer must start");
        let mut emitter = CapacityHistoryEmitter::new(&mut writer, journal_id, session_id);
        let checkpoint_targets = [
            (journal::MAX_JOURNAL_RECORDS / 4) as u64,
            (journal::MAX_JOURNAL_RECORDS / 2) as u64,
            (journal::MAX_JOURNAL_RECORDS * 3 / 4) as u64,
            journal::MAX_JOURNAL_RECORDS as u64,
        ];
        let mut checkpoint_index = 0;
        let mut checkpoints = Vec::<Vec<u64>>::new();
        let mut successful_ack_latency_ms = Vec::with_capacity(6_000);
        let mut failed_ack_latency_ms = Vec::with_capacity(4);
        let mut record_count = 0u64;
        let mut durable_sample_count = 0u64;
        let mut direct_payload_bytes = 0u64;
        let mut strokes_started = 0u64;
        let mut strokes_committed = 0u64;
        let mut last_source_sequence = 0u64;
        let mut last_native_qpc = 0u64;
        let mut last_message_sequence = 0u64;
        let mut last_app_arrival_ns = 0u128;
        let mut serialized_ack_sample_sha256 = Sha256::new();
        macro_rules! account_records {
            ($records:expr) => {{
                account_capacity_records(
                    $records,
                    &mut record_count,
                    &mut durable_sample_count,
                    &mut direct_payload_bytes,
                    &mut strokes_started,
                    &mut strokes_committed,
                    &mut last_source_sequence,
                    &mut last_native_qpc,
                    &mut last_message_sequence,
                    &mut last_app_arrival_ns,
                    &mut serialized_ack_sample_sha256,
                );
                update_capacity_checkpoints(
                    &journal_path,
                    proof_started,
                    record_count,
                    &checkpoint_targets,
                    &mut checkpoint_index,
                    &mut checkpoints,
                );
            }};
        }

        for _ in 0..1_984 {
            for (kind, sample_count) in [
                (PointerMessageKind::Down, 1),
                (PointerMessageKind::Update, 62),
                (PointerMessageKind::Up, 1),
            ] {
                assert!(Instant::now() < proof_deadline);
                let (batch_id, acknowledgement, latency_ms) = emitter.send(kind, sample_count);
                let records = match acknowledgement {
                    ProjectWriterAck::CaptureCommitted {
                        batch_id: acknowledged,
                        records,
                    } => {
                        assert_eq!(acknowledged, batch_id);
                        records
                    }
                    ProjectWriterAck::CaptureFailed { error, .. } => {
                        panic!("typical direct sample batch failed early: {error}")
                    }
                    other => panic!("unexpected typical capture ACK: {other:?}"),
                };
                assert_capacity_history_indices(&records, sample_count, true);
                successful_ack_latency_ms.push(latency_ms);
                account_records!(&records);
            }
        }

        for (kind, sample_count) in [
            (PointerMessageKind::Down, 1),
            (PointerMessageKind::Update, 124),
            (PointerMessageKind::Update, 1),
        ] {
            assert!(Instant::now() < proof_deadline);
            let (batch_id, acknowledgement, latency_ms) = emitter.send(kind, sample_count);
            let records = match acknowledgement {
                ProjectWriterAck::CaptureCommitted {
                    batch_id: acknowledged,
                    records,
                } => {
                    assert_eq!(acknowledged, batch_id);
                    records
                }
                ProjectWriterAck::CaptureFailed { error, .. } => {
                    panic!("record-cap prefix batch failed before the boundary: {error}")
                }
                other => panic!("unexpected record-cap prefix ACK: {other:?}"),
            };
            assert_capacity_history_indices(&records, sample_count, true);
            successful_ack_latency_ms.push(latency_ms);
            account_records!(&records);
        }
        assert_eq!(record_count, journal::MAX_JOURNAL_RECORDS as u64 - 1);
        assert_eq!(durable_sample_count, 127_102);
        assert_eq!(strokes_started, 1_985);
        assert_eq!(strokes_committed, 1_984);
        let snapshot_prefix_journal_bytes = fs::metadata(&journal_path).unwrap().len();

        emitter
            .writer
            .try_write_snapshot_for_capacity_proof(snapshot_path.clone())
            .expect("writer must accept a read-only snapshot checkpoint");
        wait_for_capacity_snapshot_ack(emitter.writer, proof_deadline)
            .expect("record-cap snapshot must fit its fixed bound");
        let snapshot_file_bytes = fs::metadata(&snapshot_path)
            .expect("snapshot must be written under the owned fixture")
            .len();
        assert!(
            snapshot_prefix_journal_bytes.saturating_add(snapshot_file_bytes)
                <= 2 * journal::MAX_JOURNAL_BYTES,
            "record-cap journal plus snapshot exceeded the fixture disk budget"
        );

        let (up_batch_id, up_events) = emitter.make_events(PointerMessageKind::Up, 2);
        assert_eq!(
            up_events.len(),
            3,
            "two Up history samples plus a real commit request"
        );
        let expected_up_suffix = up_events[1..].to_vec();
        let up_started = Instant::now();
        emitter
            .writer
            .try_capture_batch(up_batch_id, up_events)
            .expect("record-cap Up batch must enter the bounded queue");
        let (queued_down_id, queued_down_events) = emitter.make_events(PointerMessageKind::Down, 1);
        let expected_queued_down = queued_down_events.clone();
        let queued_down_started = Instant::now();
        emitter
            .writer
            .try_capture_batch(queued_down_id, queued_down_events)
            .expect("accepted queued Down must remain available for a rejected ACK");
        let mut up_failure_seen = false;
        let mut queued_down_failure_seen = false;
        while !up_failure_seen || !queued_down_failure_seen {
            for acknowledgement in emitter.writer.drain_acks() {
                match acknowledgement {
                    ProjectWriterAck::CaptureFailed {
                        batch_id,
                        records,
                        unwritten_events,
                        storage_limit,
                        writer_poisoned,
                        error,
                    } if batch_id == up_batch_id => {
                        assert_eq!(storage_limit, Some(JournalStorageLimit::RecordCount));
                        assert!(!writer_poisoned);
                        assert!(error.contains("journal record cap reached"));
                        assert_eq!(unwritten_events, expected_up_suffix);
                        assert_eq!(records.len(), 1);
                        assert_capacity_history_indices(&records, 1, false);
                        assert!(matches!(records[0].event, JournalEvent::PhysicalSample(_)));
                        account_records!(&records);
                        failed_ack_latency_ms.push(up_started.elapsed().as_secs_f64() * 1000.0);
                        up_failure_seen = true;
                    }
                    ProjectWriterAck::CaptureFailed {
                        batch_id,
                        records,
                        unwritten_events,
                        storage_limit,
                        writer_poisoned,
                        ..
                    } if batch_id == queued_down_id => {
                        assert!(records.is_empty());
                        assert_eq!(unwritten_events, expected_queued_down);
                        assert_eq!(storage_limit, Some(JournalStorageLimit::RecordCount));
                        assert!(!writer_poisoned);
                        failed_ack_latency_ms
                            .push(queued_down_started.elapsed().as_secs_f64() * 1000.0);
                        queued_down_failure_seen = true;
                    }
                    other => panic!("unexpected record-cap failure ACK: {other:?}"),
                }
            }
            assert!(
                Instant::now() < proof_deadline,
                "record-cap failure ACK deadline elapsed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(record_count, journal::MAX_JOURNAL_RECORDS as u64);
        let record_cap_prefix_bytes = fs::metadata(&journal_path).unwrap().len();
        let record_cap_prefix_sha256 = capacity_writer_file_sha256(emitter.writer, proof_deadline);
        assert_eq!(
            fs::metadata(&journal_path).unwrap().len(),
            record_cap_prefix_bytes
        );
        assert_eq!(
            capacity_writer_file_sha256(emitter.writer, proof_deadline),
            record_cap_prefix_sha256
        );
        let record_cap_attempted_frames = emitter.attempted_frames;
        let record_cap_batch_count = emitter.next_batch_id - 1;
        let record_finish = finish_capacity_writer(
            emitter.writer,
            Some("synthetic record-cap prefix remains incomplete".to_owned()),
            proof_deadline,
        );
        assert!(
            record_finish.is_err(),
            "full record cap must not report finalization success"
        );
        drop(emitter);
        assert_eq!(
            fs::metadata(&journal_path).unwrap().len(),
            record_cap_prefix_bytes
        );
        assert_eq!(
            capacity_file_sha256(&journal_path),
            record_cap_prefix_sha256
        );

        let full_replay_started = Instant::now();
        let full_replay = read_journal(&journal_path).expect("record-cap prefix must replay");
        let full_replay_ms = full_replay_started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(full_replay.records.len(), journal::MAX_JOURNAL_RECORDS);
        assert_eq!(
            full_replay.state.last_sequence,
            journal::MAX_JOURNAL_RECORDS as u64
        );
        assert_eq!(full_replay.state.physical_samples.len(), 127_103);
        assert_eq!(full_replay.state.active_strokes.len(), 1);
        assert!(!full_replay.recovery.truncated_final_record);
        let mut replayed_sample_sha256 = Sha256::new();
        for record in &full_replay.records {
            if matches!(&record.event, JournalEvent::PhysicalSample(_)) {
                replayed_sample_sha256.update(
                    journal::encode_record_for_capacity_proof(record).expect(
                        "replayed sample must serialize with the production journal encoder",
                    ),
                );
            }
        }
        let ack_sample_digest: [u8; 32] = serialized_ack_sample_sha256.clone().finalize().into();
        let ack_sample_sha256 =
            crate::export::hex_sha256(&ack_sample_digest).expect("format ACK sample SHA-256");
        let replayed_sample_digest: [u8; 32] = replayed_sample_sha256.finalize().into();
        let replayed_sample_sha256 = crate::export::hex_sha256(&replayed_sample_digest)
            .expect("format replayed sample SHA-256");
        assert_eq!(ack_sample_sha256, replayed_sample_sha256);

        let snapshot_tail_started = Instant::now();
        let snapshot_tail = load_with_snapshot(&journal_path, &snapshot_path)
            .expect("record-cap snapshot plus tail must validate");
        let snapshot_tail_validation_ms = snapshot_tail_started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(snapshot_tail.disposition, SnapshotDisposition::Used);
        assert_eq!(snapshot_tail.replayed_tail_records, 1);
        assert_eq!(snapshot_tail.state, full_replay.state);
        assert!(!snapshot_tail.recovery.truncated_final_record);
        drop(snapshot_tail);

        {
            let mut torn = fs::OpenOptions::new()
                .append(true)
                .open(&journal_path)
                .expect("full record-cap journal must open for the synthetic torn-tail case");
            torn.write_all(b"synthetic-torn-final-tail").unwrap();
            torn.sync_all().unwrap();
        }
        let torn_read = read_journal(&journal_path).expect("torn tail retains a readable prefix");
        assert!(torn_read.recovery.truncated_final_record);
        assert_eq!(torn_read.state, full_replay.state);
        drop(torn_read);
        let torn_snapshot = load_with_snapshot(&journal_path, &snapshot_path)
            .expect("snapshot loader must validate the torn tail prefix");
        assert_eq!(torn_snapshot.disposition, SnapshotDisposition::Used);
        assert_eq!(torn_snapshot.replayed_tail_records, 1);
        assert!(torn_snapshot.recovery.truncated_final_record);
        assert_eq!(torn_snapshot.state, full_replay.state);
        drop(torn_snapshot);
        let mut recovered_writer = JournalWriter::open_append(journal_path.clone())
            .expect("append open must recover the fixed torn final tail");
        assert!(recovered_writer.recovered_truncated_final_record());
        recovered_writer.flush().unwrap();
        drop(recovered_writer);
        let recovered_read = read_journal(&journal_path).expect("recovered prefix must reread");
        assert!(!recovered_read.recovery.truncated_final_record);
        assert_eq!(recovered_read.state, full_replay.state);
        drop(recovered_read);
        let durable_record_prefix_sha256 = capacity_file_sha256(&journal_path);
        assert_eq!(durable_record_prefix_sha256, record_cap_prefix_sha256);
        let full_record_count = full_replay.records.len();
        drop(full_replay);

        let app_writer = ProjectWriterHandle::spawn(
            JournalWriter::open_append(journal_path.clone())
                .expect("cap-full durable prefix must reopen for the controller recovery case"),
        )
        .unwrap();
        let mut app = make_test_app(
            journal_path.clone(),
            journal_id.to_owned(),
            session_id.to_owned(),
            app_writer,
            None,
            CanvasScene::default(),
            Instant::now(),
        );
        app.client_size = Some((1280, 720));
        app.canvas_origin = Some(CanvasOrigin {
            x_screen_px: 0,
            y_screen_px: 0,
        });
        let (correction_session, _, _, draft_text) = scroll_state_correction_session(journal_id);
        app.correction_session = Some(correction_session);
        let diagnostics_path = fixture_root.join("capacity-recovery-session.tsv");
        app.session_writer = Some(
            SessionWriter::create(diagnostics_path.clone(), &std::collections::BTreeMap::new())
                .expect("synthetic diagnostics file must be available"),
        );
        app.session_path = Some(diagnostics_path);
        app.project_window_launch_override = Some(Vec::new());

        let down = fixed_capacity_batch(1, PointerMessageKind::Down, 29, 1_000_000, 50_000_000, 1);
        app.probe_state
            .borrow_mut()
            .record(ProbeRecord::DirectPenHistory(down));
        app.process_pending_project_capture();
        wait_for_app_capacity_recovery(&mut app, proof_deadline);
        assert_eq!(app.direct_input_tracker.active_stroke_count(), 1);
        assert!(!app.direct_ui_pointer_owners.has_active_non_canvas_contact());
        assert_eq!(app.unwritten_capture_batches.len(), 1);
        assert_eq!(
            direct_capture_sample_count(&app.unwritten_capture_batches[0].events),
            1
        );
        assert_eq!(app.probe_state.borrow().pending_records().len(), 1);
        app.process_pending_project_capture();
        assert_eq!(app.probe_state.borrow().pending_records().len(), 1);

        app.project_capacity_close_choice_override = Some(project_dialog::CloseChoice::Cancel);
        app.request_close();
        assert_eq!(app.close_state, CloseState::Open);
        assert!(app.project_incomplete_reason.is_some());
        assert!(app.correction_session.as_ref().unwrap().is_dirty());
        assert!(
            app.correction_session
                .as_ref()
                .unwrap()
                .text()
                .contains(&draft_text)
        );
        assert_eq!(app.unwritten_capture_batches.len(), 1);
        assert_eq!(app.probe_state.borrow().pending_records().len(), 1);

        app.dispatch_pane_action(CorrectionPaneAction::NewProject);
        app.dispatch_pane_action(CorrectionPaneAction::OpenProject);
        assert_eq!(app.project_window_launch_override, Some(vec![false, true]));

        let stopped_capacity = app.project_capacity_recovery.take().unwrap();
        assert_eq!(
            app.owned_modal_preflight(true),
            Err(OwnedModalError::ActiveInteraction),
            "healthy active capture must keep the ordinary owned-modal guard"
        );
        app.project_capacity_recovery = Some(stopped_capacity);
        assert!(app.owned_modal_preflight(true).unwrap());

        app.project_capacity_close_choice_override = Some(project_dialog::CloseChoice::Save);
        app.request_close();
        let save_deadline = Instant::now() + Duration::from_secs(30);
        while (app.pending_correction.is_some() || app.close_state != CloseState::Open)
            && Instant::now() < save_deadline
        {
            app.drain_project_writer_acks();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(app.pending_correction.is_none());
        assert_eq!(app.close_state, CloseState::Open);
        assert!(app.correction_session.as_ref().unwrap().is_dirty());
        assert!(app.correction_panel_status.contains("not saved"));
        assert!(app.correction_panel_status.contains("copy"));
        assert_eq!(app.unwritten_capture_batches.len(), 1);
        assert_eq!(
            app.probe_state.borrow().pending_records().len(),
            1,
            "a failed correction Save must leave unpersisted raw probe rows in memory"
        );

        assert!(app.flush_pending_records());
        assert!(app.probe_state.borrow().pending_records().is_empty());
        assert_eq!(app.unwritten_capture_batches.len(), 1);
        assert_eq!(
            direct_capture_sample_count(&app.unwritten_capture_batches[0].events),
            1
        );

        app.project_capacity_close_choice_override = Some(project_dialog::CloseChoice::Discard);
        app.request_close();
        assert_eq!(app.close_state, CloseState::Draining);
        assert!(!app.correction_session.as_ref().unwrap().is_dirty());
        assert_eq!(app.unwritten_capture_batches.len(), 1);
        complete_test_capacity_close(&mut app, proof_deadline);
        assert_eq!(app.close_state, CloseState::Complete);
        assert!(
            app.startup_error
                .as_ref()
                .is_some_and(|error| error.contains("project journal remains partial"))
        );
        drop(app);
        assert_eq!(
            capacity_file_sha256(&journal_path),
            durable_record_prefix_sha256
        );
        let after_close = read_journal(&journal_path)
            .expect("explicit incomplete close must leave the durable prefix readable");
        assert_eq!(after_close.records.len(), full_record_count);
        assert_eq!(
            after_close.state.last_sequence,
            journal::MAX_JOURNAL_RECORDS as u64
        );
        assert_eq!(after_close.state.active_strokes.len(), 1);
        assert!(
            !after_close
                .state
                .metadata_history
                .iter()
                .any(|entry| { entry.metadata.key == "project-finalization" })
        );
        assert_eq!(
            capacity_file_sha256(&journal_path),
            durable_record_prefix_sha256
        );
        drop(after_close);

        let (header_bytes, min_line_bytes, median_line_bytes, p95_line_bytes, max_line_bytes) =
            capacity_line_statistics(&journal_path);
        assert!(max_line_bytes <= journal::MAX_JOURNAL_LINE_BYTES);
        assert_eq!(record_count, journal::MAX_JOURNAL_RECORDS as u64);
        assert_eq!(durable_sample_count, 127_103);
        assert_eq!(direct_payload_bytes, durable_sample_count * 159);
        assert_eq!(strokes_started, 1_985);
        assert_eq!(strokes_committed, 1_984);
        assert_eq!(successful_ack_latency_ms.len(), 5_955);
        assert_eq!(failed_ack_latency_ms.len(), 2);

        assert_eq!(checkpoints.len(), 4);
        assert!(checkpoints.windows(2).all(|pair| pair[0][0] < pair[1][0]));
        assert_eq!(
            checkpoints.last().unwrap()[0],
            journal::MAX_JOURNAL_RECORDS as u64
        );
        assert!(snapshot_file_bytes > 0);
        assert!(Instant::now() < proof_deadline);

        let record_cap_journal_bytes = fs::metadata(&journal_path).unwrap().len();
        assert!(record_cap_journal_bytes <= journal::MAX_JOURNAL_BYTES);
        assert!(
            record_cap_journal_bytes.saturating_add(snapshot_file_bytes)
                <= 2 * journal::MAX_JOURNAL_BYTES,
            "record-cap journal plus snapshot exceeded the fixture disk budget"
        );
        fs::remove_file(&snapshot_path).unwrap();
        fs::remove_file(&journal_path).unwrap();

        // Worst-case raw payload is measured in a separate journal and never
        // mixed into the practical 159-byte direct-marshalling profile above.
        let byte_journal_path = fixture_root.join("worst-case-byte-cap.inkj");
        let byte_journal_writer = JournalWriter::create(
            byte_journal_path.clone(),
            JournalHeader {
                journal_id: "synthetic-capacity-byte-boundary".to_owned(),
                session_id: session_id.to_owned(),
                config_id: Some("f4-synthetic-config".to_owned()),
                device_model_declared: None,
                tilt_supported_declared: Some(false),
            },
        )
        .unwrap();
        let mut byte_writer = ProjectWriterHandle::spawn(byte_journal_writer).unwrap();
        let byte_checkpoint_targets = [
            journal::MAX_JOURNAL_BYTES / 4,
            journal::MAX_JOURNAL_BYTES / 2,
            journal::MAX_JOURNAL_BYTES * 3 / 4,
            journal::MAX_JOURNAL_BYTES * 7 / 8,
            journal::MAX_JOURNAL_BYTES - journal::MAX_JOURNAL_LINE_BYTES as u64,
        ];
        let mut byte_checkpoint_index = 0;
        let mut byte_checkpoints = Vec::<Vec<u64>>::new();
        let byte_workload_started = Instant::now();
        let mut byte_emitter = CapacityHistoryEmitter::new(
            &mut byte_writer,
            "synthetic-capacity-byte-boundary",
            session_id,
        );
        let (down_batch_id, mut down_events) =
            byte_emitter.make_events(PointerMessageKind::Down, 1);
        apply_worst_case_payload(&mut down_events);
        let (down_ack, _down_ack_latency_ms) = byte_emitter.submit(down_batch_id, down_events);
        let mut byte_successful_records = 0u64;
        let mut byte_successful_samples = 0u64;
        match down_ack {
            ProjectWriterAck::CaptureCommitted {
                batch_id: acknowledged,
                records,
            } => {
                assert_eq!(acknowledged, down_batch_id);
                byte_successful_records += records.len() as u64;
                byte_successful_samples += records
                    .iter()
                    .filter(|record| matches!(&record.event, JournalEvent::PhysicalSample(_)))
                    .count() as u64;
                update_byte_capacity_checkpoints(
                    &byte_journal_path,
                    byte_workload_started,
                    byte_successful_records,
                    &byte_checkpoint_targets,
                    &mut byte_checkpoint_index,
                    &mut byte_checkpoints,
                );
            }
            ProjectWriterAck::CaptureFailed { error, .. } => {
                panic!("worst-case Down batch failed before the byte boundary: {error}")
            }
            other => panic!("unexpected worst-case Down ACK: {other:?}"),
        }
        let mut byte_update_batches = 0u64;
        let byte_snapshot_checkpoint_target = journal::MAX_JOURNAL_BYTES * 7 / 8;
        let mut byte_snapshot_checkpoint_done = false;
        let mut byte_snapshot_prefix_records = 0u64;
        let mut byte_snapshot_prefix_samples = 0u64;
        let mut byte_snapshot_prefix_file_bytes = 0u64;
        let mut byte_snapshot_file_bytes = 0u64;
        let mut byte_snapshot_write_ms = 0.0;
        let mut byte_snapshot_write_succeeded = false;
        let mut byte_snapshot_write_limit_rejected = false;
        let mut byte_snapshot_tail_sample: Option<PhysicalSample> = None;
        let mut byte_snapshot_tail_batch_id = 0u64;
        let mut byte_snapshot_tail_ack_latency_ms = 0.0;
        let mut byte_snapshot_load_ms = 0.0;
        let mut byte_snapshot_load_disposition_code = 0u8;
        let mut byte_snapshot_tail_records_replayed = 0usize;
        let mut byte_snapshot_fallback_used = false;
        let (
            byte_cap_trigger_bytes,
            byte_cap_prefix_sha256,
            byte_cap_failed_samples,
            byte_cap_failure_latency_ms,
        ) = loop {
            assert!(Instant::now() < proof_deadline);
            assert!(byte_update_batches < (journal::MAX_JOURNAL_RECORDS / 256) as u64);
            let (batch_id, mut events) = byte_emitter.make_events(PointerMessageKind::Update, 256);
            apply_worst_case_payload(&mut events);
            let (acknowledgement, latency_ms) = byte_emitter.submit(batch_id, events);
            byte_update_batches += 1;
            match acknowledgement {
                ProjectWriterAck::CaptureCommitted {
                    batch_id: acknowledged,
                    records,
                } => {
                    assert_eq!(acknowledged, batch_id);
                    byte_successful_records += records.len() as u64;
                    byte_successful_samples += records
                        .iter()
                        .filter(|record| matches!(&record.event, JournalEvent::PhysicalSample(_)))
                        .count() as u64;
                    update_byte_capacity_checkpoints(
                        &byte_journal_path,
                        byte_workload_started,
                        byte_successful_records,
                        &byte_checkpoint_targets,
                        &mut byte_checkpoint_index,
                        &mut byte_checkpoints,
                    );
                }
                ProjectWriterAck::CaptureFailed {
                    batch_id: acknowledged,
                    records,
                    unwritten_events,
                    storage_limit,
                    writer_poisoned,
                    ..
                } => {
                    assert_eq!(acknowledged, batch_id);
                    assert_eq!(storage_limit, Some(JournalStorageLimit::FileBytes));
                    assert!(!writer_poisoned);
                    byte_successful_records += records.len() as u64;
                    byte_successful_samples += records
                        .iter()
                        .filter(|record| matches!(&record.event, JournalEvent::PhysicalSample(_)))
                        .count() as u64;
                    update_byte_capacity_checkpoints(
                        &byte_journal_path,
                        byte_workload_started,
                        byte_successful_records,
                        &byte_checkpoint_targets,
                        &mut byte_checkpoint_index,
                        &mut byte_checkpoints,
                    );
                    let failed_samples = direct_capture_sample_count(&unwritten_events) as u64;
                    let bytes = fs::metadata(&byte_journal_path).unwrap().len();
                    assert!(bytes <= journal::MAX_JOURNAL_BYTES);
                    let digest = capacity_writer_file_sha256(byte_emitter.writer, proof_deadline);
                    break (bytes, digest, failed_samples, latency_ms);
                }
                other => panic!("unexpected worst-case byte-cap ACK: {other:?}"),
            }

            if !byte_snapshot_checkpoint_done
                && fs::metadata(&byte_journal_path).unwrap().len()
                    >= byte_snapshot_checkpoint_target
            {
                let prefix_replay =
                    capacity_writer_journal_read(byte_emitter.writer, proof_deadline);
                assert!(!prefix_replay.recovery.truncated_final_record);
                byte_snapshot_prefix_records = prefix_replay.state.last_sequence;
                byte_snapshot_prefix_samples =
                    u64::try_from(prefix_replay.state.physical_samples.len()).unwrap();
                assert_eq!(byte_snapshot_prefix_records, byte_successful_records);
                assert_eq!(byte_snapshot_prefix_samples, byte_successful_samples);
                assert_eq!(prefix_replay.state.active_strokes.len(), 1);
                drop(prefix_replay);

                byte_snapshot_prefix_file_bytes = fs::metadata(&byte_journal_path).unwrap().len();
                assert!(
                    byte_snapshot_prefix_file_bytes
                        <= byte_snapshot_checkpoint_target
                            .saturating_add(256 * journal::MAX_JOURNAL_LINE_BYTES as u64),
                    "near-byte snapshot checkpoint must stay within one bounded Direct Update batch"
                );
                let byte_snapshot_prefix_hash =
                    capacity_writer_file_sha256(byte_emitter.writer, proof_deadline);
                let byte_snapshot_path = default_snapshot_path(&byte_journal_path);
                assert!(!byte_snapshot_path.exists());
                let snapshot_started = Instant::now();
                byte_emitter
                    .writer
                    .try_write_snapshot_for_capacity_proof(byte_snapshot_path.clone())
                    .expect("near-byte-cap snapshot command must fit the bounded writer queue");
                let snapshot_result =
                    wait_for_capacity_snapshot_ack(byte_emitter.writer, proof_deadline);
                byte_snapshot_write_ms = snapshot_started.elapsed().as_secs_f64() * 1000.0;
                match snapshot_result {
                    Ok(()) => {
                        byte_snapshot_write_succeeded = true;
                        byte_snapshot_file_bytes = fs::metadata(&byte_snapshot_path)
                            .expect("successful near-byte snapshot must exist")
                            .len();
                        assert!(byte_snapshot_file_bytes > 0);
                        assert!(byte_snapshot_file_bytes <= journal::MAX_JOURNAL_BYTES);
                    }
                    Err(error) => {
                        assert!(
                            is_snapshot_byte_cap_error(&error),
                            "near-byte snapshot may fail only at its documented byte cap: {error}"
                        );
                        byte_snapshot_write_limit_rejected = true;
                        assert!(
                            !byte_snapshot_path.exists(),
                            "a bounded encode failure must not leave a partial sidecar"
                        );
                    }
                }
                assert_eq!(
                    capacity_writer_file_sha256(byte_emitter.writer, proof_deadline),
                    byte_snapshot_prefix_hash,
                    "writing a snapshot must not mutate the canonical journal prefix"
                );

                let (tail_batch_id, tail_events) =
                    byte_emitter.make_events(PointerMessageKind::Update, 1);
                assert_eq!(tail_events.len(), 1);
                let expected_tail_sample = tail_events
                    .iter()
                    .find_map(|event| match event {
                        DirectCaptureEvent::PhysicalSample(sample) => Some(sample.as_ref().clone()),
                        _ => None,
                    })
                    .expect("one-sample Direct Update must produce one raw sample");
                assert_eq!(expected_tail_sample.raw_payload.len(), 159);
                let tail_preceding_sequence = byte_successful_records;
                let (tail_ack, tail_latency_ms) = byte_emitter.submit(tail_batch_id, tail_events);
                let tail_records = match tail_ack {
                    ProjectWriterAck::CaptureCommitted {
                        batch_id: acknowledged,
                        records,
                    } => {
                        assert_eq!(acknowledged, tail_batch_id);
                        records
                    }
                    ProjectWriterAck::CaptureFailed { error, .. } => {
                        panic!("159-byte snapshot tail must fit below the file cap: {error}")
                    }
                    other => panic!("unexpected near-byte snapshot-tail ACK: {other:?}"),
                };
                assert_eq!(tail_records.len(), 1);
                assert_capacity_history_indices(&tail_records, 1, true);
                let JournalEvent::PhysicalSample(acknowledged_tail_sample) = &tail_records[0].event
                else {
                    panic!("one-sample Direct Update must ACK one physical sample row")
                };
                assert_eq!(tail_records[0].sequence, tail_preceding_sequence + 1);
                assert_eq!(acknowledged_tail_sample.as_ref(), &expected_tail_sample);
                assert_eq!(
                    acknowledged_tail_sample.source_api,
                    PROVISIONAL_DIRECT_SOURCE_API
                );
                assert_eq!(
                    acknowledged_tail_sample.source_device_id.as_deref(),
                    Some("session-scoped-handle-D129")
                );
                assert_eq!(acknowledged_tail_sample.pointer_id, Some(29));
                assert_eq!(
                    acknowledged_tail_sample.config_id.as_deref(),
                    Some("f4-synthetic-config")
                );
                byte_successful_records += 1;
                byte_successful_samples += 1;
                byte_snapshot_tail_sample = Some(expected_tail_sample);
                byte_snapshot_tail_batch_id = tail_batch_id;
                byte_snapshot_tail_ack_latency_ms = tail_latency_ms;
                update_byte_capacity_checkpoints(
                    &byte_journal_path,
                    byte_workload_started,
                    byte_successful_records,
                    &byte_checkpoint_targets,
                    &mut byte_checkpoint_index,
                    &mut byte_checkpoints,
                );
                byte_snapshot_checkpoint_done = true;

                let prefix_hash_after_tail =
                    capacity_writer_file_sha256(byte_emitter.writer, proof_deadline);
                assert_ne!(prefix_hash_after_tail, byte_snapshot_prefix_hash);
                let load_started = Instant::now();
                let snapshot_tail = capacity_writer_snapshot_replay(
                    byte_emitter.writer,
                    byte_snapshot_path.clone(),
                    proof_deadline,
                );
                byte_snapshot_load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
                byte_snapshot_tail_records_replayed = snapshot_tail.replayed_tail_records;
                match &snapshot_tail.disposition {
                    SnapshotDisposition::Used => {
                        assert!(byte_snapshot_write_succeeded);
                        assert_eq!(snapshot_tail.replayed_tail_records, 1);
                        byte_snapshot_load_disposition_code = 1;
                    }
                    SnapshotDisposition::Missing => {
                        assert!(byte_snapshot_write_limit_rejected);
                        assert!(!byte_snapshot_path.exists());
                        assert_eq!(snapshot_tail.replayed_tail_records, 0);
                        byte_snapshot_fallback_used = true;
                        byte_snapshot_load_disposition_code = 2;
                    }
                    SnapshotDisposition::Rejected(reason) => {
                        assert!(byte_snapshot_write_succeeded);
                        assert!(
                            is_snapshot_byte_cap_error(reason),
                            "near-byte snapshot load may fall back only at its documented byte cap: {reason}"
                        );
                        assert_eq!(snapshot_tail.replayed_tail_records, 0);
                        byte_snapshot_fallback_used = true;
                        byte_snapshot_load_disposition_code = 3;
                    }
                }
                assert!(!snapshot_tail.recovery.truncated_final_record);
                let hash_before_snapshot_replay_drop =
                    capacity_writer_file_sha256(byte_emitter.writer, proof_deadline);
                assert_eq!(hash_before_snapshot_replay_drop, prefix_hash_after_tail);
                let canonical_state =
                    capacity_writer_journal_read(byte_emitter.writer, proof_deadline).state;
                assert_eq!(snapshot_tail.state, canonical_state);
                assert_eq!(canonical_state.last_sequence, byte_successful_records);
                assert_eq!(
                    canonical_state.physical_samples.len() as u64,
                    byte_successful_samples
                );
                assert_eq!(canonical_state.active_strokes.len(), 1);
                let durable_tail_sample = canonical_state
                    .physical_samples
                    .last()
                    .expect("near-byte canonical state must include the Direct tail sample");
                assert_eq!(durable_tail_sample.sequence, tail_preceding_sequence + 1);
                assert_eq!(
                    &durable_tail_sample.sample,
                    byte_snapshot_tail_sample
                        .as_ref()
                        .expect("near-byte snapshot tail sample was captured")
                );
                drop(canonical_state);
                drop(snapshot_tail);
                assert_eq!(
                    capacity_writer_file_sha256(byte_emitter.writer, proof_deadline),
                    prefix_hash_after_tail,
                    "snapshot and canonical replay must leave the journal bytes unchanged"
                );
            }
        };
        assert!(byte_successful_records < journal::MAX_JOURNAL_RECORDS as u64);
        assert!(byte_successful_samples < journal::MAX_JOURNAL_RECORDS as u64);
        assert!(byte_snapshot_checkpoint_done);
        assert!(byte_snapshot_prefix_file_bytes >= byte_snapshot_checkpoint_target);
        assert!(byte_snapshot_prefix_file_bytes < journal::MAX_JOURNAL_BYTES);
        assert!(byte_checkpoints.iter().any(|checkpoint| {
            checkpoint[1] == byte_snapshot_prefix_file_bytes
                && checkpoint[1] >= byte_snapshot_checkpoint_target
        }));
        assert!(byte_snapshot_prefix_records > 0);
        assert!(byte_snapshot_prefix_samples > 0);
        assert!(byte_snapshot_write_succeeded ^ byte_snapshot_write_limit_rejected);
        assert_eq!(
            byte_snapshot_load_disposition_code != 1,
            byte_snapshot_fallback_used
        );
        assert_eq!(
            byte_snapshot_tail_records_replayed,
            if byte_snapshot_load_disposition_code == 1 {
                1
            } else {
                0
            }
        );
        assert!(byte_snapshot_tail_sample.is_some());
        assert!(byte_cap_failed_samples > 0);
        assert_eq!(byte_checkpoints.len(), byte_checkpoint_targets.len());
        assert!(
            byte_checkpoints
                .windows(2)
                .all(|pair| pair[0][1] < pair[1][1])
        );
        assert!(byte_checkpoints.last().unwrap()[1] >= *byte_checkpoint_targets.last().unwrap());
        assert!(byte_checkpoints.last().unwrap()[1] <= byte_cap_trigger_bytes);
        let (extra_update_id, mut extra_update_events) =
            byte_emitter.make_events(PointerMessageKind::Update, 1);
        apply_worst_case_payload(&mut extra_update_events);
        let expected_extra_update = extra_update_events.clone();
        let (extra_byte_ack, _) = byte_emitter.submit(extra_update_id, extra_update_events);
        match extra_byte_ack {
            ProjectWriterAck::CaptureFailed {
                records,
                unwritten_events,
                storage_limit,
                writer_poisoned,
                ..
            } => {
                assert!(records.is_empty());
                assert_eq!(unwritten_events, expected_extra_update);
                assert_eq!(storage_limit, Some(JournalStorageLimit::FileBytes));
                assert!(!writer_poisoned);
            }
            other => panic!("post-cap worst-case Update was not retained: {other:?}"),
        }
        assert_eq!(
            fs::metadata(&byte_journal_path).unwrap().len(),
            byte_cap_trigger_bytes
        );
        assert_eq!(
            capacity_writer_file_sha256(byte_emitter.writer, proof_deadline),
            byte_cap_prefix_sha256
        );
        drop(byte_emitter);
        let byte_finish = finish_capacity_writer(
            &mut byte_writer,
            Some("synthetic byte-cap prefix remains incomplete".to_owned()),
            proof_deadline,
        );
        drop(byte_writer);
        let byte_read = read_journal(&byte_journal_path)
            .expect("worst-case byte-cap prefix must remain readable");
        assert!(!byte_read.recovery.truncated_final_record);
        let byte_finalization = byte_read
            .state
            .metadata_history
            .iter()
            .find(|entry| entry.metadata.key == "project-finalization");
        if byte_finish.is_ok() {
            assert!(byte_finalization.is_some());
        }
        if let Some(finalization) = byte_finalization {
            assert!(
                finalization
                    .metadata
                    .value
                    .contains("synthetic byte-cap prefix remains incomplete")
            );
            assert_ne!(finalization.metadata.value, "complete-local-save");
        }
        let byte_final_bytes = fs::metadata(&byte_journal_path).unwrap().len();
        assert!(byte_final_bytes <= journal::MAX_JOURNAL_BYTES);
        assert!(
            byte_final_bytes.saturating_add(byte_snapshot_file_bytes)
                <= 2 * journal::MAX_JOURNAL_BYTES,
            "near-byte journal plus snapshot exceeded the fixture disk budget"
        );
        let (_, _, _, _, byte_max_line_bytes) = capacity_line_statistics(&byte_journal_path);
        assert!(byte_max_line_bytes < journal::MAX_JOURNAL_LINE_BYTES);
        drop(byte_read);

        let (
            readonly_startup_near_byte_prefix_bytes,
            readonly_startup_near_byte_prefix_records,
            readonly_startup_full_batch_metadata_rows,
            readonly_startup_origin_boundary_prefix_bytes,
            readonly_startup_origin_reservation_bytes,
            readonly_startup_origin_boundary_records,
        ) = verify_near_byte_startup_falls_back_without_a_partial_epoch(&fixture_root);

        let peak_working_set_bytes = current_process_peak_working_set_bytes()
            .expect("hosted Windows process peak working set must be measurable");
        assert!(
            peak_working_set_bytes <= PROCESS_MEMORY_BUDGET_BYTES,
            "synthetic project capacity proof exceeded its bounded working set"
        );
        let fixture_bytes = fs::read_dir(&fixture_root)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum::<u64>();
        assert!(fixture_bytes <= 3 * journal::MAX_JOURNAL_BYTES);

        let mut sorted_ack_latency = successful_ack_latency_ms.clone();
        let ack_min_ms = *sorted_ack_latency
            .iter()
            .min_by(|left, right| left.total_cmp(right))
            .unwrap();
        let ack_max_ms = *sorted_ack_latency
            .iter()
            .max_by(|left, right| left.total_cmp(right))
            .unwrap();
        let ack_p50_ms = capacity_percentile(&mut sorted_ack_latency, 50);
        let ack_p95_ms = capacity_percentile(&mut sorted_ack_latency, 95);
        let ack_p99_ms = capacity_percentile(&mut sorted_ack_latency, 99);
        let mut proof = serde_json::Map::new();
        for section in [
            serde_json::json!({
                "schema_version": 1,
                "synthetic_only": 1,
                "hardware_or_model_evidence": 0,
                "native_frame_struct_bytes": std::mem::size_of::<windows_sys::Win32::UI::Input::Pointer::POINTER_PEN_INFO>(),
                "owned_pointer_sample_struct_bytes": std::mem::size_of::<OwnedPointerSample>(),
                "physical_sample_struct_shallow_bytes": std::mem::size_of::<PhysicalSample>(),
                "direct_raw_dwp3_bytes_per_sample": 159,
                "direct_profile_raw_payload_bytes_per_sample": 159,
                "direct_profile_raw_payload_sample_count": durable_sample_count,
                "direct_profile_payload_bytes": direct_payload_bytes,
                "direct_sample_rows_serialized_sha256": ack_sample_sha256,
                "direct_profile_durable_samples_and_frames": durable_sample_count,
                "direct_profile_attempted_frames": record_cap_attempted_frames,
                "direct_profile_strokes_started": strokes_started,
                "direct_profile_strokes_committed": strokes_committed,
                "direct_profile_successful_records": record_count,
                "direct_profile_batch_count": record_cap_batch_count,
                "direct_down_one_sample_batches": 1_986,
                "direct_update_62_sample_batches": 1_984,
                "direct_update_124_sample_batches": 1,
                "direct_update_one_sample_batches": 1,
                "direct_up_one_sample_batches": 1_984,
                "direct_up_two_sample_batches": 1,
                "project_writer_command_queue_capacity": project_runtime::COMMAND_CAPACITY,
                "project_writer_ack_queue_capacity": project_runtime::ACK_CAPACITY,
                "project_writer_queued_sample_capacity": project_runtime::QUEUED_SAMPLE_CAPACITY,
                "native_history_entry_limit": win32_pointer::MAX_HISTORY_ENTRIES,
                "probe_pending_record_capacity": win32_pointer::MAX_RETAINED_RECORDS,
                "direct_in_memory_sample_capacity": win32_pointer::MAX_RETAINED_SAMPLES,
                "direct_profile_successful_ack_count": successful_ack_latency_ms.len(),
                "direct_profile_failed_ack_count": failed_ack_latency_ms.len(),
                "direct_profile_ack_latency_min_ms": ack_min_ms,
                "direct_profile_ack_latency_p50_ms": ack_p50_ms,
                "direct_profile_ack_latency_p95_ms": ack_p95_ms,
                "direct_profile_ack_latency_p99_ms": ack_p99_ms,
                "direct_profile_ack_latency_max_ms": ack_max_ms,
                "direct_profile_ack_latency_observations": successful_ack_latency_ms.len(),
                "direct_profile_failed_ack_latency_ms": failed_ack_latency_ms
            }),
            serde_json::json!({
                "record_limit_records": journal::MAX_JOURNAL_RECORDS,
                "record_limit_file_bytes_at_cap": record_cap_journal_bytes,
                "record_limit_unwritten_suffix_events": expected_up_suffix.len(),
                "record_limit_unwritten_suffix_samples": direct_capture_sample_count(
                    &expected_up_suffix
                ),
                "record_limit_queued_after_cap_events": expected_queued_down.len(),
                "record_limit_queued_after_cap_samples": direct_capture_sample_count(
                    &expected_queued_down
                ),
                "record_limit_prefix_unchanged_after_rejection": 1,
                "record_limit_full_replay_ms": full_replay_ms,
                "record_limit_snapshot_prefix_sequence": journal::MAX_JOURNAL_RECORDS as u64 - 1,
                "record_limit_snapshot_prefix_file_bytes": snapshot_prefix_journal_bytes,
                "record_limit_snapshot_file_bytes": snapshot_file_bytes,
                "record_limit_snapshot_tail_validation_ms": snapshot_tail_validation_ms,
                "record_limit_snapshot_tail_records": 1,
                "record_limit_snapshot_state_equals_full_replay": 1,
                "record_limit_torn_tail_recovered": 1,
                "journal_line_limit_bytes": journal::MAX_JOURNAL_LINE_BYTES,
                "direct_header_line_bytes": header_bytes,
                "direct_record_line_min_bytes": min_line_bytes,
                "direct_record_line_median_bytes": median_line_bytes,
                "direct_record_line_p95_bytes": p95_line_bytes,
                "direct_record_line_max_bytes": max_line_bytes
            }),
            serde_json::json!({
                "worst_case_payload_limit_bytes": journal::MAX_RAW_PAYLOAD_BYTES,
                "worst_case_raw_payload_bytes_per_sample": journal::MAX_RAW_PAYLOAD_BYTES,
                "worst_case_raw_payload_successful_sample_count": byte_successful_samples - 1,
                "worst_case_raw_payload_successful_bytes":
                    (byte_successful_samples - 1) * journal::MAX_RAW_PAYLOAD_BYTES as u64,
                "worst_case_successful_records_before_byte_rejection": byte_successful_records - 1,
                "worst_case_successful_samples_before_byte_rejection": byte_successful_samples - 1,
                "byte_workload_total_successful_records_before_rejection": byte_successful_records,
                "byte_workload_total_successful_samples_before_rejection": byte_successful_samples,
                "worst_case_update_batch_samples": 256,
                "worst_case_update_batches_committed_before_byte_rejection": byte_update_batches - 1,
                "worst_case_update_batches_attempted_through_rejection": byte_update_batches,
                "worst_case_byte_checkpoint_targets_bytes": byte_checkpoint_targets,
                "worst_case_byte_checkpoints": byte_checkpoints,
                "worst_case_rejected_suffix_samples": byte_cap_failed_samples,
                "worst_case_byte_rejection_ack_latency_ms": byte_cap_failure_latency_ms,
                "worst_case_file_bytes_at_rejection": byte_cap_trigger_bytes,
                "worst_case_prefix_unchanged_after_rejection": 1,
                "worst_case_file_bytes_after_finish_attempt": byte_final_bytes,
                "worst_case_finish_ack_succeeded": u8::from(byte_finish.is_ok()),
                "worst_case_record_line_max_bytes": byte_max_line_bytes,
                "near_byte_snapshot_checkpoint_target_bytes": byte_snapshot_checkpoint_target,
                "near_byte_snapshot_prefix_file_bytes": byte_snapshot_prefix_file_bytes,
                "near_byte_snapshot_prefix_records": byte_snapshot_prefix_records,
                "near_byte_snapshot_prefix_samples": byte_snapshot_prefix_samples,
                "near_byte_snapshot_prefix_hash_unchanged": 1,
                "near_byte_snapshot_write_ms": byte_snapshot_write_ms,
                "near_byte_snapshot_file_bytes": byte_snapshot_file_bytes,
                "near_byte_snapshot_write_succeeded": u8::from(byte_snapshot_write_succeeded),
                "near_byte_snapshot_write_rejected_by_byte_cap":
                    u8::from(byte_snapshot_write_limit_rejected),
                "near_byte_snapshot_tail_batch_id": byte_snapshot_tail_batch_id,
                "near_byte_snapshot_tail_sample_count": 1,
                "near_byte_snapshot_tail_raw_payload_bytes": 159,
                "near_byte_snapshot_tail_ack_latency_ms": byte_snapshot_tail_ack_latency_ms,
                "near_byte_snapshot_load_ms": byte_snapshot_load_ms,
                "near_byte_snapshot_load_disposition_code": byte_snapshot_load_disposition_code,
                "near_byte_snapshot_tail_records_replayed": byte_snapshot_tail_records_replayed
            }),
            serde_json::json!({
                "near_byte_snapshot_canonical_state_equals_full_replay": 1,
                "near_byte_snapshot_canonical_fallback_used": u8::from(byte_snapshot_fallback_used),
                "near_byte_snapshot_journal_hash_unchanged_by_snapshot_and_replay": 1,
                "near_byte_snapshot_and_journal_within_two_caps": 1,
                "process_peak_working_set_bytes": peak_working_set_bytes,
                "process_working_set_budget_bytes": PROCESS_MEMORY_BUDGET_BYTES,
                "fixture_disk_bytes": fixture_bytes,
                "proof_runtime_ms": proof_started.elapsed().as_millis(),
                "proof_runtime_guard_ms": PROOF_DEADLINE.as_millis(),
                "controller_cap_close_cancel_save_discard_new_open_verified": 1,
                "controller_record_cap_failed_on_down_without_late_up": 1,
                "controller_pending_down_retained_after_cancel_and_failed_save": 1,
                "controller_diagnostic_flush_preserved_failed_suffix": 1,
                "controller_correction_save_failure_kept_draft": 1,
                "file_byte_limit_bytes": journal::MAX_JOURNAL_BYTES,
                "readonly_startup_near_byte_prefix_bytes": readonly_startup_near_byte_prefix_bytes,
                "readonly_startup_near_byte_prefix_records":
                    readonly_startup_near_byte_prefix_records,
                "readonly_startup_full_batch_metadata_rows":
                    readonly_startup_full_batch_metadata_rows,
                "readonly_startup_partial_batch_preflighted": 1,
                "readonly_startup_smaller_batch_writable": 1,
                "readonly_startup_prefix_unchanged": 1,
                "readonly_origin_boundary_prefix_bytes":
                    readonly_startup_origin_boundary_prefix_bytes,
                "readonly_startup_reserved_origin_rows": 2,
                "readonly_startup_origin_reservation_bytes":
                    readonly_startup_origin_reservation_bytes,
                "readonly_startup_origin_boundary_records":
                    readonly_startup_origin_boundary_records,
                "readonly_startup_metadata_batch_fits_without_origin_rows": 1,
                "readonly_startup_origin_reservations_force_readonly": 1,
                "readonly_startup_origin_boundary_prefix_unchanged": 1
            }),
        ] {
            let serde_json::Value::Object(fields) = section else {
                unreachable!("capacity proof section must be a JSON object");
            };
            proof.extend(fields);
        }
        let proof = serde_json::Value::Object(proof);
        let proof_bytes = serde_json::to_vec_pretty(&proof).unwrap();
        let mut proof_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&proof_path)
            .expect("numeric capacity manifest must not overwrite a prior artifact");
        proof_file.write_all(&proof_bytes).unwrap();
        proof_file.flush().unwrap();
        proof_file.sync_all().unwrap();
    }
}
