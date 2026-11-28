//! Small, owned Win32 project-dialog and child-process boundary.

use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::HWND,
    UI::{
        Controls::Dialogs::{
            CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER,
            OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        },
        WindowsAndMessaging::{
            IDCANCEL, IDNO, IDYES, MB_DEFBUTTON3, MB_ICONERROR, MB_ICONWARNING, MB_OK,
            MB_TASKMODAL, MB_YESNOCANCEL, MessageBoxW,
        },
    },
};

const DIALOG_PATH_UNITS: usize = 32_768;
const FILE_FILTER: &str = "LassoInk project (*.inkj)\0*.inkj\0All files (*.*)\0*.*\0\0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProjectDialogKind {
    New,
    Open,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectLaunchRequest {
    pub(crate) path: PathBuf,
    pub(crate) open_existing: bool,
}

pub(crate) fn project_launch_request(
    kind: ProjectDialogKind,
    selection: Option<PathBuf>,
) -> Option<ProjectLaunchRequest> {
    selection.map(|path| ProjectLaunchRequest {
        path,
        open_existing: kind == ProjectDialogKind::Open,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CloseChoice {
    Save,
    Discard,
    Cancel,
}

pub(crate) fn choose_project_path(
    owner: HWND,
    initial_directory: &Path,
    kind: ProjectDialogKind,
) -> io::Result<Option<PathBuf>> {
    let initial_directory = wide_null(initial_directory.as_os_str())?;
    let title = wide_null(OsStr::new(match kind {
        ProjectDialogKind::New => "Create a new LassoInk project",
        ProjectDialogKind::Open => "Open a LassoInk project",
    }))?;
    let filter = FILE_FILTER.encode_utf16().collect::<Vec<_>>();
    let extension = wide_null(OsStr::new("inkj"))?;
    let mut file_buffer = vec![0u16; DIALOG_PATH_UNITS];
    if kind == ProjectDialogKind::New {
        let default_name = default_new_project_name();
        let encoded = default_name.encode_wide().collect::<Vec<_>>();
        if encoded.len() >= file_buffer.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "default project name exceeds the dialog buffer",
            ));
        }
        file_buffer[..encoded.len()].copy_from_slice(&encoded);
    }
    let n_max_file = u32::try_from(file_buffer.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "project dialog buffer exceeds the Win32 size field",
        )
    })?;
    // SAFETY: OPENFILENAMEW is a C structure whose zeroed optional pointers
    // and scalar fields represent null/zero. Every pointer assigned below
    // refers to a local buffer kept alive through the synchronous dialog call.
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = u32::try_from(std::mem::size_of::<OPENFILENAMEW>()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "OPENFILENAMEW size exceeds its Win32 size field",
        )
    })?;
    dialog.hwndOwner = owner;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.nFilterIndex = 1;
    dialog.lpstrFile = file_buffer.as_mut_ptr();
    dialog.nMaxFile = n_max_file;
    dialog.lpstrInitialDir = initial_directory.as_ptr();
    dialog.lpstrTitle = title.as_ptr();
    dialog.lpstrDefExt = extension.as_ptr();
    dialog.Flags = OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST;
    if kind == ProjectDialogKind::Open {
        dialog.Flags |= OFN_FILEMUSTEXIST;
    }

    // SAFETY: `dialog` has the exact Windows structure size and all pointed-to
    // buffers remain live and writable/readable until the common dialog exits.
    let selected = unsafe {
        match kind {
            ProjectDialogKind::New => GetSaveFileNameW(&mut dialog),
            ProjectDialogKind::Open => GetOpenFileNameW(&mut dialog),
        }
    };
    if selected == 0 {
        // SAFETY: this is the documented immediate error query for the common
        // dialog call made above; zero means the user canceled.
        let error = unsafe { CommDlgExtendedError() };
        if error == 0 {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(error as i32));
    }

    let terminator = file_buffer
        .iter()
        .position(|unit| *unit == 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "project dialog returned an unterminated path",
            )
        })?;
    if terminator == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "project dialog returned an empty path",
        ));
    }
    let selected_path = PathBuf::from(OsString::from_wide(&file_buffer[..terminator]));
    if kind == ProjectDialogKind::New && selected_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a project already exists at that path; choose a new name",
        ));
    }
    Ok(Some(selected_path))
}

pub(crate) fn launch_project_window(
    project_path: &Path,
    open_existing: bool,
    capture_mode: &str,
    provider_config: Option<&OsStr>,
    provider_id: Option<&OsStr>,
) -> io::Result<Child> {
    let executable = std::env::current_exe()?;
    let arguments = project_launch_arguments(
        project_path,
        open_existing,
        capture_mode,
        provider_config,
        provider_id,
    );
    Command::new(executable).args(arguments).spawn()
}

fn project_launch_arguments(
    project_path: &Path,
    open_existing: bool,
    capture_mode: &str,
    provider_config: Option<&OsStr>,
    provider_id: Option<&OsStr>,
) -> Vec<OsString> {
    let mut arguments = Vec::with_capacity(8);
    arguments.push(OsString::from(if open_existing {
        "--open-project"
    } else {
        "--project-path"
    }));
    arguments.push(project_path.as_os_str().to_owned());
    arguments.push(OsString::from("--capture-mode"));
    arguments.push(OsString::from(capture_mode));
    if let Some(path) = provider_config {
        arguments.push(OsString::from("--provider-config"));
        arguments.push(path.to_owned());
    }
    if let Some(provider_id) = provider_id {
        arguments.push(OsString::from("--provider-id"));
        arguments.push(provider_id.to_owned());
    }
    arguments
}

pub(crate) fn ask_close_choice(owner: HWND, message: &str) -> CloseChoice {
    let Ok(message) = wide_null(OsStr::new(message)) else {
        return CloseChoice::Cancel;
    };
    let Ok(title) = wide_null(OsStr::new("Unsaved project text")) else {
        return CloseChoice::Cancel;
    };
    // SAFETY: both strings are NUL-terminated and remain alive for the modal
    // call; `owner` is the live Winit HWND that requested the close.
    let response = unsafe {
        MessageBoxW(
            owner,
            message.as_ptr(),
            title.as_ptr(),
            MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON3 | MB_TASKMODAL,
        )
    };
    close_choice_from_response(response)
}

fn close_choice_from_response(response: i32) -> CloseChoice {
    match response {
        IDYES => CloseChoice::Save,
        IDNO => CloseChoice::Discard,
        IDCANCEL => CloseChoice::Cancel,
        _ => CloseChoice::Cancel,
    }
}

pub(crate) fn show_error(owner: HWND, title: &str, message: &str) {
    let title = wide_null(OsStr::new(title));
    let message = wide_null(OsStr::new(message));
    let (Ok(title), Ok(message)) = (title, message) else {
        return;
    };
    // SAFETY: both strings are NUL-terminated and live through MessageBoxW.
    unsafe {
        MessageBoxW(
            owner,
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_TASKMODAL,
        );
    }
}

/// Called only after `run_window` has returned and its capture hooks are gone;
/// live-window error boxes instead use `ProbeApp::with_owned_modal`.
pub(crate) fn show_startup_error(message: &str) {
    show_error(0, "LassoInk could not open the project", message);
}

fn wide_null(value: &OsStr) -> io::Result<Vec<u16>> {
    let units = value.encode_wide().collect::<Vec<_>>();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Win32 dialog text contains a NUL code unit",
        ));
    }
    let mut output = units;
    output.push(0);
    Ok(output)
}

fn default_new_project_name() -> OsString {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    OsString::from(format!("project-{timestamp}-{}.inkj", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::{
        CloseChoice, ProjectDialogKind, close_choice_from_response, project_launch_arguments,
        project_launch_request,
    };
    use std::{ffi::OsStr, path::Path};
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDNO, IDYES};

    #[test]
    fn launch_arguments_preserve_paths_as_typed_arguments_without_shell_text() {
        let path = Path::new(r"C:\Users\example\Lasso Ink\nét.inkj");
        let args = project_launch_arguments(
            path,
            true,
            "direct",
            Some(OsStr::new(r"C:\Users\example\provider config.json")),
            Some(OsStr::new("local-provider")),
        );

        assert_eq!(args[0], "--open-project");
        assert_eq!(args[1], path.as_os_str());
        assert_eq!(args[2], "--capture-mode");
        assert_eq!(args[3], "direct");
        assert_eq!(args[4], "--provider-config");
        assert_eq!(args[5], r"C:\Users\example\provider config.json");
        assert_eq!(args[6], "--provider-id");
        assert_eq!(args[7], "local-provider");
    }

    #[test]
    fn new_and_open_dialog_actions_remain_distinct() {
        assert_ne!(ProjectDialogKind::New, ProjectDialogKind::Open);
        assert_ne!(CloseChoice::Save, CloseChoice::Discard);
        assert_ne!(CloseChoice::Cancel, CloseChoice::Save);
    }

    #[test]
    fn canceled_project_dialog_produces_no_launch_request() {
        assert_eq!(project_launch_request(ProjectDialogKind::New, None), None);
        assert_eq!(project_launch_request(ProjectDialogKind::Open, None), None);
    }

    #[test]
    fn selected_project_dialog_preserves_exact_path_and_operation() {
        let path = Path::new(r"C:\Users\example\Lasso Ink\project.inkj").to_path_buf();
        assert_eq!(
            project_launch_request(ProjectDialogKind::New, Some(path.clone())),
            Some(super::ProjectLaunchRequest {
                path: path.clone(),
                open_existing: false,
            })
        );
        assert_eq!(
            project_launch_request(ProjectDialogKind::Open, Some(path.clone())),
            Some(super::ProjectLaunchRequest {
                path,
                open_existing: true,
            })
        );
    }

    #[test]
    fn close_prompt_maps_save_discard_and_cancel_with_cancel_as_fallback() {
        assert_eq!(close_choice_from_response(IDYES), CloseChoice::Save);
        assert_eq!(close_choice_from_response(IDNO), CloseChoice::Discard);
        assert_eq!(close_choice_from_response(IDCANCEL), CloseChoice::Cancel);
        assert_eq!(close_choice_from_response(0), CloseChoice::Cancel);
    }
}
