//! Windows Known Folder based storage roots for user-owned LassoInk data.

use std::{ffi::OsString, io, os::windows::ffi::OsStringExt, path::PathBuf, ptr};

use windows_sys::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_LocalAppData, FOLDERID_Profile,
        SHGetKnownFolderPath,
    },
};

const APP_DIRECTORY_NAME: &str = "LassoInk";
const MAX_KNOWN_FOLDER_PATH_UNITS: usize = 32_767;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AppDirectories {
    pub(crate) local_app_data: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) projects: PathBuf,
    pub(crate) diagnostics: PathBuf,
}

pub(crate) fn app_directories() -> io::Result<AppDirectories> {
    local_app_data_root().map(|root| directories_under(&root))
}

pub(crate) fn project_picker_directory() -> io::Result<PathBuf> {
    for folder in [&FOLDERID_Documents, &FOLDERID_Profile, &FOLDERID_Desktop] {
        let Ok(path) = known_folder_path(folder, "user folder") else {
            continue;
        };
        if path.is_absolute() && path.is_dir() {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Windows did not provide a usable user folder for the project picker",
    ))
}

fn local_app_data_root() -> io::Result<PathBuf> {
    known_folder_path(&FOLDERID_LocalAppData, "LocalAppData")
}

fn known_folder_path(
    folder_id: &windows_sys::core::GUID,
    folder_name: &str,
) -> io::Result<PathBuf> {
    let mut raw_path = ptr::null_mut();
    // SAFETY: the known-folder GUID is static, the token is null for the
    // current user, and `raw_path` is writable storage for the API result.
    let result = unsafe { SHGetKnownFolderPath(folder_id, 0, 0, &mut raw_path) };
    let owned_path = CoTaskMemPath(raw_path);
    if result < 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    if owned_path.0.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Windows returned no {folder_name} path"),
        ));
    }

    let mut length = 0usize;
    // SAFETY: SHGetKnownFolderPath returns a NUL-terminated UTF-16 string.
    while length < MAX_KNOWN_FOLDER_PATH_UNITS && unsafe { *owned_path.0.add(length) } != 0 {
        length = length.checked_add(1).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Windows {folder_name} path is too long"),
            )
        })?;
    }
    if length == MAX_KNOWN_FOLDER_PATH_UNITS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Windows {folder_name} path exceeds the Win32 path bound"),
        ));
    }
    if length == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Windows returned an empty {folder_name} path"),
        ));
    }
    // SAFETY: `length` was measured up to the terminator in the API-owned
    // buffer and the guard keeps that buffer alive for this copy.
    let units = unsafe { std::slice::from_raw_parts(owned_path.0, length) };
    Ok(PathBuf::from(OsString::from_wide(units)))
}

fn directories_under(local_app_data: &std::path::Path) -> AppDirectories {
    let app_root = local_app_data.join(APP_DIRECTORY_NAME);
    AppDirectories {
        local_app_data: local_app_data.to_path_buf(),
        root: app_root.clone(),
        projects: app_root.join("Projects"),
        diagnostics: app_root.join("Diagnostics"),
    }
}

struct CoTaskMemPath(*mut u16);

impl Drop for CoTaskMemPath {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer is the allocation returned by
            // SHGetKnownFolderPath and is freed exactly once here.
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::directories_under;
    use std::path::Path;

    #[test]
    fn project_and_diagnostic_roots_are_separate_children_of_local_appdata() {
        let directories = directories_under(Path::new(r"C:\Users\example\AppData\Local"));

        assert_eq!(
            directories.projects,
            Path::new(r"C:\Users\example\AppData\Local\LassoInk\Projects")
        );
        assert_eq!(
            directories.diagnostics,
            Path::new(r"C:\Users\example\AppData\Local\LassoInk\Diagnostics")
        );
    }
}
