//! Replacing the running app with a downloaded update. JS has verified the
//! archive by the time it gets here. See docs/updates.md.

#![cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]

use std::path::{Component, Path, PathBuf};

use napi::bindgen_prelude::{AsyncTask, Error, Result, Uint8Array};
use napi::Task;
use napi_derive::napi;

fn failed(action: &str, error: impl std::fmt::Display) -> Error {
    Error::from_reason(format!("{action}: {error}"))
}

/// What an update replaces: the `.app` bundle on macOS, the executable on
/// Linux. Fails, saying why, when this copy cannot be replaced.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn update_target() -> Result<PathBuf> {
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|error| failed("Unable to find the running app", error))?;
    let app = packaged_app(&executable).ok_or_else(|| {
        Error::from_reason("Only a packaged app can be updated, not one running under solo dev, bun or node")
    })?;
    #[cfg(target_os = "macos")]
    if app.components().any(|part| part.as_os_str() == "AppTranslocation") {
        return Err(Error::from_reason(
            "macOS runs this app from a temporary copy; move it to the Applications folder first",
        ));
    }
    require_replaceable(app)?;
    Ok(app.to_path_buf())
}

#[cfg(target_os = "macos")]
fn packaged_app(executable: &Path) -> Option<&Path> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    (macos.ends_with("Contents/MacOS"))
        .then(|| contents.parent())
        .flatten()
        .filter(|bundle| bundle.extension().is_some_and(|extension| extension == "app"))
}

#[cfg(target_os = "linux")]
fn packaged_app(executable: &Path) -> Option<&Path> {
    crate::application::is_compiled_app(executable).then_some(executable)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn require_replaceable(app: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let writable = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
    };
    let folder = app.parent().unwrap_or(app);
    if !writable(folder) {
        return Err(Error::from_reason(format!(
            "The app cannot be updated: {} is not writable",
            folder.display()
        )));
    }
    // Moving a folder also changes the folder itself. A Linux executable is
    // replaced without being written to.
    if app.is_dir() && !writable(app) {
        return Err(Error::from_reason(format!(
            "The app cannot be updated: {} is not writable",
            app.display()
        )));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn update_target() -> Result<PathBuf> {
    Err(Error::from_reason("App updates are supported only on macOS and Linux"))
}

/// Hidden folders beside the app, on its disk so that a rename can swap them.
fn staging_prefix(app: &Path) -> String {
    let name = app.file_name().unwrap_or_default().to_string_lossy();
    format!(".{name}.solo-update-")
}

/// Unpack `archive` beside `app`; returns the path of `entry` in it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn stage(app: &Path, archive: &[u8], entry: &Path) -> Result<PathBuf> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if !entry.components().all(|part| matches!(part, Component::Normal(_))) {
        return Err(Error::from_reason("The update names an app outside its archive"));
    }
    let folder = app.parent().unwrap_or(app);
    let prefix = staging_prefix(app);
    remove_leftovers(folder, &prefix);
    let staging = (0..)
        .map(|number| folder.join(format!("{prefix}{}-{number}", std::process::id())))
        .find(|path| !path.exists())
        .unwrap();
    std::fs::create_dir(&staging).map_err(|error| failed("Unable to unpack the update", error))?;

    let unpack = || -> std::io::Result<()> {
        let mut tar = Command::new("tar")
            .args(["-xzf", "-", "--no-same-owner", "-C"])
            .arg(&staging)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let written = tar.stdin.take().unwrap().write_all(archive);
        let output = tar.wait_with_output()?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            return Err(std::io::Error::other(message.trim().to_string()));
        }
        written
    };
    let staged = staging.join(entry);
    let result = unpack()
        .map_err(|error| failed("Unable to unpack the update", error))
        .and_then(|()| {
            let found = staged.symlink_metadata().is_ok_and(|entry| {
                if cfg!(target_os = "macos") { entry.is_dir() } else { entry.is_file() }
            });
            found.then_some(()).ok_or_else(|| Error::from_reason("The update's archive does not hold the app"))
        });
    if let Err(error) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    Ok(staged)
}

/// Remove the folders of processes that ended before installing.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn remove_leftovers(folder: &Path, prefix: &str) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
            .filter(|pid| *pid > 0);
        if pid.is_some_and(|pid| unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Put `staged` in the place of `app` in one step, then drop the staging
/// folder, which on macOS now holds the old app.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn swap(app: &Path, staged: &Path) -> Result<()> {
    let prefix = staging_prefix(app);
    let staging = staged
        .ancestors()
        .find(|path| path.parent() == app.parent())
        .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(&prefix)))
        .ok_or_else(|| Error::from_reason("The update was not unpacked beside the app"))?;
    replace(app, staged).map_err(|error| failed("Unable to replace the app", error))?;
    let _ = std::fs::remove_dir_all(staging);
    Ok(())
}

#[cfg(target_os = "macos")]
fn replace(app: &Path, staged: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let app = std::ffi::CString::new(app.as_os_str().as_bytes())?;
    let staged = std::ffi::CString::new(staged.as_os_str().as_bytes())?;
    match unsafe { libc::renamex_np(staged.as_ptr(), app.as_ptr(), libc::RENAME_SWAP) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn replace(app: &Path, staged: &Path) -> std::io::Result<()> {
    std::fs::rename(staged, app)
}

/// Throws, saying why, when this copy of the app cannot be replaced.
#[napi]
pub fn check_update_target() -> Result<()> {
    update_target().map(drop)
}

pub struct StageUpdateTask {
    archive: Vec<u8>,
    entry: String,
}

#[napi]
impl Task for StageUpdateTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> Result<Self::Output> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let staged = stage(&update_target()?, &self.archive, Path::new(&self.entry))?;
            staged
                .into_os_string()
                .into_string()
                .map_err(|_| Error::from_reason("The app's path is not valid Unicode"))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            update_target().map(|_| String::new())
        }
    }

    fn resolve(&mut self, _env: napi::Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}

/// Unpack a verified update beside the app. Resolves the unpacked app's path,
/// for `installUpdate`.
#[napi]
pub fn stage_update(archive: Uint8Array, entry: String) -> AsyncTask<StageUpdateTask> {
    AsyncTask::new(StageUpdateTask { archive: archive.to_vec(), entry })
}

/// Replace the app with the one `stageUpdate` unpacked, quit and open it.
#[napi]
pub fn install_update(staged: String) -> Result<()> {
    let app = update_target()?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    swap(&app, Path::new(&staged))?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = staged;
    crate::application::restart(Some(app))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    struct Folder(PathBuf);
    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("solo-updates-{}-{name}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ENTRY: &str = if cfg!(target_os = "macos") { "Tasks.app" } else { "tasks-2/bin/tasks" };

    fn write_app(app: &Path, content: &str) {
        let file = if cfg!(target_os = "macos") { app.join("Contents/MacOS/Tasks") } else { app.into() };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn read_app(app: &Path) -> String {
        let file = if cfg!(target_os = "macos") { app.join("Contents/MacOS/Tasks") } else { app.into() };
        fs::read_to_string(file).unwrap()
    }

    /// An installed app, and an archive holding its next version.
    fn setup(name: &str) -> (Folder, PathBuf, Vec<u8>) {
        let folder = Folder::new(name);
        let app = folder.0.join("installed").join(if cfg!(target_os = "macos") { "Tasks.app" } else { "tasks" });
        write_app(&app, "old");
        let next = folder.0.join("next");
        write_app(&next.join(ENTRY), "new");
        let archive = folder.0.join("next.tar.gz");
        let root = Path::new(ENTRY).iter().next().unwrap();
        let status = Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(&next).arg(root).status();
        assert!(status.unwrap().success());
        let bytes = fs::read(archive).unwrap();
        (folder, app, bytes)
    }

    fn siblings(app: &Path) -> usize {
        fs::read_dir(app.parent().unwrap()).unwrap().count()
    }

    #[test]
    fn replaces_the_app_and_leaves_nothing_behind() {
        let (_folder, app, archive) = setup("replace");
        let staged = stage(&app, &archive, Path::new(ENTRY)).unwrap();
        assert_eq!(read_app(&app), "old");
        swap(&app, &staged).unwrap();
        assert_eq!(read_app(&app), "new");
        assert_eq!(siblings(&app), 1);
    }

    #[test]
    fn a_bad_archive_or_entry_leaves_only_the_old_app() {
        let (_folder, app, archive) = setup("bad");
        assert!(stage(&app, b"not an archive", Path::new(ENTRY)).is_err());
        assert!(stage(&app, &archive, Path::new("Other.app")).unwrap_err().reason.contains("does not hold"));
        for outside in ["../Tasks.app", "/Tasks.app"] {
            assert!(stage(&app, &archive, Path::new(outside)).unwrap_err().reason.contains("outside"));
        }
        assert!(swap(&app, &app.with_file_name("elsewhere")).is_err());
        assert_eq!(read_app(&app), "old");
        assert_eq!(siblings(&app), 1);
    }

    #[test]
    fn staging_removes_folders_of_ended_processes_only() {
        let (_folder, app, archive) = setup("leftovers");
        let mut ended = Command::new("true").spawn().unwrap();
        ended.wait().unwrap();
        let leftover = |pid: u32| app.with_file_name(format!("{}{pid}-0", staging_prefix(&app)));
        let (dead, live) = (leftover(ended.id()), leftover(std::process::id()));
        fs::create_dir(&dead).unwrap();
        fs::create_dir(&live).unwrap();
        stage(&app, &archive, Path::new(ENTRY)).unwrap();
        assert!(!dead.exists());
        assert!(live.exists());
    }

    #[test]
    fn refuses_apps_it_cannot_replace() {
        use std::os::unix::fs::PermissionsExt;
        // The test binary is not in a bundle; `bun` is not a compiled app.
        #[cfg(target_os = "macos")]
        assert!(update_target().unwrap_err().reason.contains("packaged"));
        #[cfg(target_os = "linux")]
        assert!(packaged_app(Path::new("/home/me/.bun/bin/bun")).is_none());

        let (_folder, app, _archive) = setup("permissions");
        assert!(require_replaceable(&app).is_ok());
        let folder = app.parent().unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
        let refused = require_replaceable(&app);
        fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
        // Root may write anywhere.
        if unsafe { libc::geteuid() } != 0 {
            assert!(refused.unwrap_err().reason.contains("not writable"));
        }
    }
}
