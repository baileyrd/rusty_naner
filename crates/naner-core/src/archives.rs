//! Port of Naner.Archives: extractor dispatch by extension with the C#
//! strategy order, single-subdirectory flattening, and the same log lines.
//!
//! Differences from C# (deliberate, MIGRATION_ANALYSIS §2.3/§4.3):
//! - `.zip` extracts natively (as in C#, different library).
//! - `.tar.xz` extracts natively (pure Rust xz + tar) with the C# 7z.exe
//!   two-stage shell-out kept as a fallback when native extraction fails.
//! - `.7z` and `.msi` remain shell-outs (7z.exe / msiexec), `.exe` installers
//!   run directly with the per-vendor argument defaults.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::logger;

/// Extract an archive to a directory, mirroring
/// `ArchiveExtractorService.ExtractArchive`.
///
/// `elevation_fallback`: when an `.exe` installer cannot run because it needs
/// administrator rights, unpack its files with 7-Zip into `target_dir` instead
/// (see [`extract_installer_payload`]). Off for installers whose output only
/// works when the installer itself ran.
pub fn extract_archive(
    archive_path: &Path,
    target_dir: &Path,
    vendor_name: &str,
    seven_zip_path: Option<&Path>,
    installer_args: Option<&[String]>,
    naner_root: &Path,
    elevation_fallback: bool,
) -> bool {
    if !archive_path.is_file() {
        logger::failure(&format!(
            "    Extraction error: Archive not found: {}",
            archive_path.display()
        ));
        return false;
    }

    let name = archive_path.to_string_lossy().to_lowercase();
    if name.ends_with(".zip") {
        extract_zip(archive_path, target_dir)
    } else if name.ends_with(".tar.xz") {
        extract_tar_xz(archive_path, target_dir, vendor_name, seven_zip_path)
    } else if name.ends_with(".7z") {
        extract_7z(archive_path, target_dir, vendor_name, seven_zip_path)
    } else if name.ends_with(".msi") {
        extract_msi(archive_path, target_dir)
    } else if name.ends_with(".exe") {
        run_exe_installer(
            archive_path,
            target_dir,
            vendor_name,
            installer_args,
            naner_root,
            elevation_fallback.then_some(seven_zip_path).flatten(),
        )
    } else {
        let extension = archive_path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        logger::warning(&format!("    Unsupported archive format: {extension}"));
        false
    }
}

/// Plain zip extraction with overwrite and NO flattening — the
/// naner-bundle.zip path (`ZipFile.ExtractToDirectory(..., overwrite:
/// true)` in `NanerUpdater`), where the archive's layout IS the tree.
pub fn extract_zip_plain(archive_path: &Path, target_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;
    let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    archive.extract(target_dir).map_err(|e| e.to_string())
}

/// `ArchiveUtilities.FlattenSingleSubdirectory`: when extraction produced
/// exactly one entry and it is a directory, hoist its contents via the
/// rename-based strategy (no copying, symlink-safe).
pub fn flatten_single_subdirectory(target_dir: &Path) -> std::io::Result<()> {
    let entries: Vec<PathBuf> = std::fs::read_dir(target_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    if entries.len() != 1 || !entries[0].is_dir() {
        return Ok(());
    }

    let parent = target_dir.parent().unwrap_or(Path::new("."));
    let target_name = target_dir.file_name().unwrap_or_default().to_os_string();
    let mut temp_name = target_name.clone();
    temp_name.push("_flatten_temp");
    let temp_parent = parent.join(&temp_name);

    // Rename target -> temp, move inner dir to target's name, delete temp.
    std::fs::rename(target_dir, &temp_parent)?;
    let inner_name = entries[0].file_name().unwrap_or_default().to_os_string();
    let inner_path = temp_parent.join(inner_name);
    std::fs::rename(&inner_path, target_dir)?;
    let _ = std::fs::remove_dir_all(&temp_parent);
    Ok(())
}

fn extract_zip(archive_path: &Path, target_dir: &Path) -> bool {
    let result = (|| -> Result<(), String> {
        std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;
        let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        archive.extract(target_dir).map_err(|e| e.to_string())?;
        flatten_single_subdirectory(target_dir).map_err(|e| e.to_string())
    })();

    match result {
        Ok(()) => true,
        Err(e) => {
            logger::failure(&format!("    ZIP extraction failed: {e}"));
            false
        }
    }
}

fn extract_tar_xz(
    archive_path: &Path,
    target_dir: &Path,
    vendor_name: &str,
    seven_zip_path: Option<&Path>,
) -> bool {
    // Native path first (new capability; removes the 7-Zip bootstrap
    // dependency for MSYS2).
    match extract_tar_xz_native(archive_path, target_dir) {
        Ok(()) => return true,
        Err(e) => {
            logger::warning(&format!(
                "    Native .tar.xz extraction failed: {e}; trying 7-Zip fallback"
            ));
        }
    }
    extract_tar_xz_via_7z(archive_path, target_dir, vendor_name, seven_zip_path)
}

fn extract_tar_xz_native(archive_path: &Path, target_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;

    logger::info("    Extracting .xz...");
    // Stream-decompress the xz into an intermediate .tar next to the source
    // (same two-stage shape as the C# 7z flow — bounded memory for the
    // ~400 MB MSYS2 archive).
    let tar_path = tar_path_for(archive_path);
    {
        let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
        let mut reader = std::io::BufReader::new(file);
        let tar_file = std::fs::File::create(&tar_path).map_err(|e| e.to_string())?;
        let mut writer = std::io::BufWriter::new(tar_file);
        lzma_rs::xz_decompress(&mut reader, &mut writer).map_err(|e| format!("{e:?}"))?;
    }

    logger::info("    Extracting .tar...");
    let result = (|| -> Result<(), String> {
        let tar_file = std::fs::File::open(&tar_path).map_err(|e| e.to_string())?;
        let mut archive = tar::Archive::new(std::io::BufReader::new(tar_file));
        archive.set_preserve_permissions(false);
        // Windows without developer mode can't create symlinks; skip entries
        // that fail rather than aborting the whole tree (§4.3 risk note).
        for entry in archive.entries().map_err(|e| e.to_string())? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            if let Err(e) = entry.unpack_in(target_dir) {
                let path = entry.path().map(|p| p.display().to_string());
                logger::debug(
                    &format!("    Skipped entry {:?}: {e}", path.unwrap_or_default()),
                    false,
                );
            }
        }
        Ok(())
    })();

    let _ = std::fs::remove_file(&tar_path);
    result?;

    flatten_single_subdirectory(target_dir).map_err(|e| e.to_string())
}

fn extract_tar_xz_via_7z(
    archive_path: &Path,
    target_dir: &Path,
    vendor_name: &str,
    seven_zip_path: Option<&Path>,
) -> bool {
    let Some(seven_zip) = seven_zip_path.filter(|p| p.is_file()) else {
        logger::warning("    7-Zip not found");
        logger::info(&format!(
            "    {vendor_name} downloaded to: {}",
            archive_path.display()
        ));
        logger::info(&format!(
            "    Please extract manually to: {}",
            target_dir.display()
        ));
        return false;
    };

    if std::fs::create_dir_all(target_dir).is_err() {
        return false;
    }

    logger::info("    Extracting .xz...");
    let archive_dir = archive_path.parent().unwrap_or(Path::new("."));
    if !run_7z(seven_zip, archive_path, archive_dir, "extract .xz") {
        return false;
    }

    let tar_path = tar_path_for(archive_path);
    if !tar_path.is_file() {
        logger::warning("    .tar file not found after extraction");
        return false;
    }

    logger::info("    Extracting .tar...");
    let ok = run_7z(seven_zip, &tar_path, target_dir, "extract .tar");
    let _ = std::fs::remove_file(&tar_path);
    if !ok {
        return false;
    }

    flatten_single_subdirectory(target_dir).is_ok()
}

fn extract_7z(
    archive_path: &Path,
    target_dir: &Path,
    vendor_name: &str,
    seven_zip_path: Option<&Path>,
) -> bool {
    let Some(seven_zip) = seven_zip_path.filter(|p| p.is_file()) else {
        logger::warning("    7-Zip not found");
        logger::info(&format!(
            "    {vendor_name} downloaded to: {}",
            archive_path.display()
        ));
        logger::info(&format!(
            "    Please extract manually to: {}",
            target_dir.display()
        ));
        return false;
    };

    if std::fs::create_dir_all(target_dir).is_err() {
        return false;
    }

    logger::info("    Extracting .7z archive...");
    if !run_7z(seven_zip, archive_path, target_dir, "extract .7z") {
        return false;
    }
    flatten_single_subdirectory(target_dir).is_ok()
}

/// `foo.tar.xz` → `foo.tar` (suffix matched case-insensitively, rest of the
/// path untouched — the C# `Replace(..., OrdinalIgnoreCase)` on the suffix).
fn tar_path_for(archive_path: &Path) -> PathBuf {
    let s = archive_path.to_string_lossy();
    // Matched against the original string, not a lowercased copy: offsets
    // taken from a lowercased copy can land mid-character (see
    // `paths::match_ranges_ignore_case`).
    match crate::paths::match_ranges_ignore_case(&s, ".tar.xz").last() {
        Some(range) => PathBuf::from(format!("{}.tar", &s[..range.start])),
        None => archive_path.with_extension("tar"),
    }
}

/// `x "<src>" -o"<dst>" -y`, draining output to avoid pipe deadlocks.
fn run_7z(seven_zip: &Path, archive: &Path, out_dir: &Path, operation: &str) -> bool {
    let output = Command::new(seven_zip)
        .arg("x")
        .arg(archive)
        .arg(format!("-o{}", out_dir.display()))
        .arg("-y")
        .output();

    match output {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            logger::warning(&format!(
                "    Failed to {operation} (exit code {})",
                out.status.code().unwrap_or(-1)
            ));
            // 7-Zip says why on stderr (or, for a few errors, stdout).
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            );
            for line in text.lines().filter(|l| !l.trim().is_empty()).take(4) {
                logger::debug(&format!("    7-Zip: {}", line.trim()), false);
            }
            false
        }
        Err(_) => {
            logger::warning(&format!("    Failed to start 7-Zip for {operation}"));
            false
        }
    }
}

/// `msiexec /a "<msi>" /qn TARGETDIR="<dst>"` + the 7-Zip-specific
/// `Files/7-Zip` hoist.
fn extract_msi(archive_path: &Path, target_dir: &Path) -> bool {
    let result = (|| -> Result<bool, String> {
        std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;

        let status = Command::new("msiexec.exe")
            .arg("/a")
            .arg(archive_path)
            .arg("/qn")
            .arg(format!("TARGETDIR={}", target_dir.display()))
            .status()
            .map_err(|e| e.to_string())?;

        // The 7-Zip MSI drops payload under Files/7-Zip; move it up.
        let files_dir = target_dir.join("Files").join("7-Zip");
        if files_dir.is_dir() {
            for entry in std::fs::read_dir(&files_dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                if entry.path().is_file() {
                    let dest = target_dir.join(entry.file_name());
                    let _ = std::fs::remove_file(&dest);
                    std::fs::rename(entry.path(), dest).map_err(|e| e.to_string())?;
                }
            }
            let _ = std::fs::remove_dir_all(target_dir.join("Files"));
        }

        Ok(status.success())
    })();

    match result {
        Ok(ok) => ok,
        Err(e) => {
            logger::failure(&format!("    MSI extraction failed: {e}"));
            false
        }
    }
}

/// `USERPROFILE`/`HOME`/`APPDATA`/`LOCALAPPDATA`/`TEMP`/`TMP`, pointed into
/// naner's own home tree -- the same redirect a launched terminal profile
/// gets from `naner.json`'s `EnvironmentVariables` (see `run_launcher`'s
/// `setup_environment`), for a subprocess spawned by `naner install`/
/// `update-vendors` instead. That code path never runs the launcher's
/// environment setup, so without this a spawned installer or package
/// manager inherits the host's raw environment and writes any home-relative
/// dotfile straight into the real Windows profile. Empty when `home/`
/// doesn't exist yet (a naner root mid-init), which callers treat as "set
/// nothing" by iterating zero pairs.
pub(crate) fn home_isolation_envs(naner_root: &Path) -> Vec<(String, String)> {
    let home = naner_root.join("home");
    if !home.is_dir() {
        return Vec::new();
    }
    vec![
        ("USERPROFILE".into(), home.display().to_string()),
        ("HOME".into(), home.display().to_string()),
        (
            "APPDATA".into(),
            home.join("AppData").join("Roaming").display().to_string(),
        ),
        (
            "LOCALAPPDATA".into(),
            home.join("AppData").join("Local").display().to_string(),
        ),
        ("TEMP".into(), home.join(".tmp").display().to_string()),
        ("TMP".into(), home.join(".tmp").display().to_string()),
    ]
}

/// `USERNAME`/`USERDOMAIN`, resolved directly from the process token via
/// `GetUserNameExW` rather than trusted from the inherited environment.
///
/// Reported live: Anaconda's silent installer (`/S /D=<target>`) exited
/// with code 2 on every attempt, `install.log` showing `CreateDirectory:
/// can't create "$INSTDIR\tmp" (err=5)` -- ACCESS_DENIED -- immediately
/// after `$INSTDIR` itself was created, before a single package was
/// written. Constructor-built installers (Anaconda/Miniconda) hardened
/// against CVE-2025-64343 by revoking generic write on `$INSTDIR` for
/// Authenticated Users/BUILTIN Users/Domain Users right after creating it
/// (`main.nsi.tmpl`'s `AccessControl::RevokeOnFile`/`SetOnFile ...
/// "GenericRead + GenericExecute"`), then compensate for a non-elevated
/// run by granting `FullAccess` back to `$USERDOMAIN\$USERNAME` --
/// read from the environment with `ReadEnvStr`, not queried from Windows.
/// A process tree that never had those two variables set (observed here:
/// present env had `USERPROFILE` but no `USERNAME`/`USERDOMAIN` at all) or
/// which lost them somewhere upstream ends up compensating an empty
/// principal, and every write under `$INSTDIR` fails from that point on --
/// reproduced identically running the installer directly, bypassing naner
/// entirely, confirming the gap is in the ambient environment naner (or
/// whatever launched it) handed the subprocess, not in `naner`'s own
/// argument construction. `GetUserNameExW(NameSamCompatible)` returns
/// `DOMAIN\username` (or `COMPUTER\username` for a local account) from the
/// actual token regardless of what the parent process's environment
/// carried, so the compensating grant always targets a real, resolvable
/// principal. Empty when the call fails, which callers treat as "set
/// nothing" the same way `home_isolation_envs` does for a missing `home/`.
#[cfg(windows)]
fn identity_envs() -> Vec<(String, String)> {
    use windows_sys::Win32::Security::Authentication::Identity::{
        GetUserNameExW, NameSamCompatible,
    };

    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe { GetUserNameExW(NameSamCompatible, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return Vec::new();
    }
    let sam = String::from_utf16_lossy(&buf[..len as usize]);
    match sam.split_once('\\') {
        Some((domain, user)) if !domain.is_empty() && !user.is_empty() => vec![
            ("USERDOMAIN".into(), domain.to_string()),
            ("USERNAME".into(), user.to_string()),
        ],
        _ => Vec::new(),
    }
}

#[cfg(not(windows))]
fn identity_envs() -> Vec<(String, String)> {
    Vec::new()
}

/// `ExeInstallerExtractor`: run the installer silently with per-vendor
/// argument defaults and `%TARGETDIR%`/`$TARGETDIR` substitution.
///
/// Deliberately does NOT pre-create `target_dir` the way the archive
/// extractors above do -- an installer .exe creates its own destination.
/// Reported live: Anaconda's silent installer (`/S /D=<target>`) exited
/// with code 2 on every attempt. Anaconda/Miniconda's constructor-based
/// installer refuses to proceed when the target directory already exists,
/// even empty -- interactively it prompts "directory already exists,
/// continue?", and in silent mode that prompt has no way to be answered,
/// so it aborts instead. Pre-creating an empty `target_dir` here tripped
/// that check on the very first install.
fn run_exe_installer(
    installer_path: &Path,
    target_dir: &Path,
    vendor_name: &str,
    installer_args: Option<&[String]>,
    naner_root: &Path,
    elevation_fallback: Option<&Path>,
) -> bool {
    let arguments =
        build_installer_arguments(installer_path, target_dir, vendor_name, installer_args);
    logger::info(&format!(
        "    Running installer: {}",
        installer_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    ));
    logger::debug(&format!("    Arguments: {}", arguments.join(" ")), false);

    let mut command = Command::new(installer_path);
    command.args(&arguments);

    // Every home-relative dotfile an installer might write on its own
    // initiative -- Anaconda's NSIS installer registers its base env into
    // `~/.conda/environments.txt` as its very last step, no user action
    // involved -- must land inside naner's tree, not the real profile.
    // `naner install`/`update-vendors` run this subprocess outside the
    // launcher path (`run_launcher`'s `setup_environment` never executes),
    // so without this override the installer inherits the host's raw
    // environment and writes there instead, unnoticed until someone goes
    // looking at `%USERPROFILE%\.conda\environments.txt` and finds every
    // naner install/reinstall ever run on the box listed in it.
    for (key, value) in home_isolation_envs(naner_root) {
        command.env(key, value);
    }

    // See `identity_envs`: a constructor-built installer (Anaconda,
    // Miniconda) needs a real `USERDOMAIN`/`USERNAME` to grant itself
    // write access back after its own CVE-2025-64343 hardening revokes it;
    // an inherited environment that lacks (or lost) those two variables
    // silently breaks every subsequent package write.
    for (key, value) in identity_envs() {
        command.env(key, value);
    }

    // rustup needs RUSTUP_HOME/CARGO_HOME pointed into the vendor dir.
    let file_name = installer_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let vendor = vendor_name.to_lowercase();
    if file_name.contains("rustup") || vendor.contains("rust") {
        command.env("RUSTUP_HOME", target_dir.join(".rustup"));
        command.env("CARGO_HOME", target_dir.join(".cargo"));
    }

    // A real installer (Anaconda's NSIS installer, `rustup-init.exe`) writes
    // an Add/Remove Programs entry and, for some, a Start Menu folder,
    // regardless of the target directory naner gave it -- unlike every
    // archive-extracted vendor, whose whole footprint is `target_dir`. Snap
    // both before running it so the diff below can strip exactly what this
    // run added, on success or failure alike (a failed install can still
    // have self-registered before it errored out).
    let registry_before = os_registration::uninstall_keys();
    let start_menu_before = os_registration::start_menu_entries();
    let run_started = std::time::SystemTime::now();

    let mut needs_elevation = false;
    let mut result = match command.output() {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            needs_elevation = out.status.code() == Some(ERROR_CANCELLED);
            logger::failure(&format!(
                "    Installer exited with code {}",
                out.status.code().unwrap_or(-1)
            ));
            false
        }
        Err(e) => {
            needs_elevation = is_elevation_failure(&e);
            logger::failure(&format!("    Installer execution failed: {e}"));
            false
        }
    };

    for key in os_registration::uninstall_keys().difference(&registry_before) {
        os_registration::delete_uninstall_key(key);
    }
    // The diff misses a reinstall: the installer rewrites the key the previous
    // install left (same name), so it was already in `registry_before`. An
    // entry whose uninstaller lives in this vendor's own tree -- or in the
    // `.staging` twin older naner versions ran installers in, a path that no
    // longer exists -- is this vendor's leftover, whenever it appeared.
    // Scoped to this vendor: other vendors' entries are left to their own
    // reinstall.
    let mut owned = vec![target_dir.to_path_buf()];
    if let (Some(vendor_root), Some(name)) = (target_dir.parent(), target_dir.file_name()) {
        owned.push(vendor_root.join(".staging").join(name));
    }
    for dir in &owned {
        for key in os_registration::uninstall_keys_under(dir) {
            os_registration::delete_uninstall_key(&key);
        }
    }
    // Same gap for the Start Menu: a reinstall rewrites the shortcut folder
    // the previous install left, so the diff alone keeps it. A pre-existing
    // entry goes only when this run rewrote it *and* every shortcut in it
    // points into this vendor's tree; a user's own shortcut, or another
    // app's, is never touched.
    for entry in os_registration::start_menu_entries() {
        let added = !start_menu_before.contains(&entry);
        if added || (touched_since(&entry, run_started) && shortcuts_all_point_into(&entry, &owned))
        {
            let _ = if entry.is_dir() {
                std::fs::remove_dir_all(&entry)
            } else {
                std::fs::remove_file(&entry)
            };
        }
    }

    if !result && needs_elevation {
        match elevation_fallback {
            Some(seven_zip) if seven_zip.is_file() => {
                logger::warning(
                    "    The installer needs administrator rights; unpacking its files \
                     into the vendor folder instead...",
                );
                result = extract_installer_payload(installer_path, target_dir, seven_zip);
            }
            _ => logger::info(
                "    The installer needs administrator rights. Run naner from an elevated \
                 console, or install 7-Zip so its files can be unpacked without one.",
            ),
        }
    }

    result
}

/// `ERROR_ACCESS_DENIED`, `ERROR_ELEVATION_REQUIRED` and `ERROR_CANCELLED`:
/// what starting an installer reports when it needs administrator rights and
/// this process has none, or the prompt for them was dismissed.
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_ELEVATION_REQUIRED: i32 = 740;
const ERROR_CANCELLED: i32 = 1223;

fn is_elevation_failure(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_ELEVATION_REQUIRED | ERROR_CANCELLED)
    )
}

/// Put an installer's application files into `target_dir` without running it,
/// for when running it would need UAC.
///
/// Most installers are an archive with a stub on the front, so 7-Zip opens
/// them. The shapes seen in the vendor set, which the layout step below
/// handles:
/// - electron-builder NSIS (Obsidian, Orca, Paper, Antigravity): the app is a
///   nested `$PLUGINSDIR\app-64.7z`;
/// - a 7z self-extractor wrapping a `core\` directory (Zen);
/// - a plain NSIS archive whose files sit at the top level.
///
/// Inno Setup installers (Zed, TickTick, HiFile) are not an archive 7-Zip can
/// open, so they fail here and the vendor still needs an elevated install.
///
/// This is unpacking, not installing: no shortcuts, registry entries,
/// services or file associations are created. `target_dir` is left empty or
/// absent when it fails.
fn extract_installer_payload(installer: &Path, target_dir: &Path, seven_zip: &Path) -> bool {
    // A failed installer run can leave a partial tree; start clean.
    let _ = std::fs::remove_dir_all(target_dir);

    let scratch = match (target_dir.parent(), target_dir.file_name()) {
        (Some(parent), Some(name)) => {
            parent.join(format!(".{}.installer-extract", name.to_string_lossy()))
        }
        _ => return false,
    };
    let _ = std::fs::remove_dir_all(&scratch);
    if std::fs::create_dir_all(&scratch).is_err() {
        return false;
    }

    let ok = if run_7z(seven_zip, installer, &scratch, "open the installer") {
        let placed = place_installer_payload(&scratch, target_dir, |archive, dest| {
            run_7z(seven_zip, archive, dest, "unpack the app payload")
        });
        if !placed {
            logger::failure(
                "    No application files found inside the installer (an Inno Setup installer \
                 cannot be unpacked; it has to be run, which needs administrator rights here)",
            );
        }
        placed
    } else {
        logger::failure(
            "    7-Zip cannot open this installer (an Inno Setup installer has to be run, \
             so it needs administrator rights here)",
        );
        false
    };

    let _ = std::fs::remove_dir_all(&scratch);
    if !ok {
        let _ = std::fs::remove_dir_all(target_dir);
    }
    ok
}

/// The layout step of [`extract_installer_payload`]: move the application
/// files out of `scratch` (what 7-Zip made of the installer) into `target`.
/// `unpack` extracts a nested archive: `(archive, destination)`.
fn place_installer_payload(
    scratch: &Path,
    target: &Path,
    unpack: impl Fn(&Path, &Path) -> bool,
) -> bool {
    if std::fs::create_dir_all(target).is_err() {
        return false;
    }

    // electron-builder NSIS: the app is `app-64.7z` (the x64 build; the
    // installer also carries 32-bit and arm64 ones).
    let nested = scratch.join("$PLUGINSDIR").join("app-64.7z");
    if nested.is_file() {
        return unpack(&nested, target) && contains_executable(target);
    }

    // Mozilla-style: the whole app lives under `core\` (Zen). One rename of
    // the directory, which needs the destination not to exist yet.
    let core = scratch.join("core");
    if core.is_dir() {
        let _ = std::fs::remove_dir(target);
        return move_path(&core, target) && contains_executable(target);
    }

    // Plain NSIS: top-level files, minus the installer's own scaffolding.
    let Ok(entries) = std::fs::read_dir(scratch) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `$PLUGINSDIR`, `$R0` (the uninstaller) and `[NSIS].nsi` are the
        // installer's own, not the application's.
        if name.starts_with('$') || name.starts_with('[') {
            continue;
        }
        if !move_path(&entry.path(), &target.join(&name)) {
            return false;
        }
    }
    contains_executable(target)
}

/// Rename `from` to `to`, waiting out the transient "access denied" Windows
/// gives while Defender and the search indexer are still scanning files that
/// 7-Zip has just written (a 450 MB browser tree lost this race on every
/// try), then copying as a last resort.
fn move_path(from: &Path, to: &Path) -> bool {
    const DELAYS_SECS: [u64; 6] = [1, 2, 4, 8, 15, 30];
    for delay in DELAYS_SECS {
        if std::fs::rename(from, to).is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_secs(delay));
    }
    if std::fs::rename(from, to).is_ok() {
        return true;
    }
    logger::debug("    Rename kept failing; copying the files instead", false);
    copy_recursive(from, to).is_ok() && {
        let _ = if from.is_dir() {
            std::fs::remove_dir_all(from)
        } else {
            std::fs::remove_file(from)
        };
        true
    }
}

fn copy_recursive(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map(|_| ())
    }
}

/// Whether `dir` holds an `.exe` anywhere in its tree -- the check that what
/// was unpacked is an application and not an empty shell.
fn contains_executable(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let path = e.path();
        if path.is_dir() {
            contains_executable(&path)
        } else {
            path.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("exe"))
        }
    })
}

/// `.lnk` files making up a Start Menu entry: the entry itself, or every one
/// inside it when it is a folder.
fn shortcut_files(entry: &Path) -> Vec<PathBuf> {
    if !entry.is_dir() {
        let is_lnk = entry
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        return if is_lnk {
            vec![entry.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    std::fs::read_dir(entry)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .flat_map(|e| shortcut_files(&e.path()))
        .collect()
}

/// Whether the entry, or a shortcut in it, was written at or after `since`
/// (less a little slack for filesystem timestamp granularity).
fn touched_since(entry: &Path, since: std::time::SystemTime) -> bool {
    let since = since
        .checked_sub(std::time::Duration::from_secs(2))
        .unwrap_or(since);
    let recent = |p: &Path| {
        p.metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t >= since)
    };
    recent(entry) || shortcut_files(entry).iter().any(|l| recent(l))
}

/// Whether the entry holds at least one shortcut and every one of them
/// targets a path under one of `dirs`.
fn shortcuts_all_point_into(entry: &Path, dirs: &[PathBuf]) -> bool {
    let links = shortcut_files(entry);
    !links.is_empty()
        && links.iter().all(|l| {
            std::fs::read(l).is_ok_and(|bytes| dirs.iter().any(|d| lnk_references(&bytes, d)))
        })
}

/// Whether a `.lnk` file's bytes name a path under `dir`. A shell link stores
/// its target both as ANSI (`LocalBasePath`) and UTF-16LE (relative path,
/// working directory), so either encoding counts. Compared case-insensitively
/// as Windows paths are; reading the bytes avoids a COM `IShellLink` round
/// trip for what is only a containment check.
fn lnk_references(bytes: &[u8], dir: &Path) -> bool {
    let needle = format!(
        r"{}\",
        dir.to_string_lossy()
            .replace('/', r"\")
            .trim_end_matches('\\')
    )
    .to_lowercase();
    let haystack: Vec<u8> = bytes.iter().map(u8::to_ascii_lowercase).collect();
    let wide: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let contains = |n: &[u8]| haystack.windows(n.len()).any(|w| w == n);
    contains(needle.as_bytes()) || contains(&wide)
}

/// OS-level state a real installer `.exe` can register outside the vendor's
/// own directory tree, diffed before/after rather than guessed by name: an
/// installer's own Start Menu folder name, or a versioned Add/Remove
/// Programs display name (e.g. "Anaconda3 2026.07-1 (Python 3.14.6
/// 64-bit)"), is per-vendor, per-release knowledge that breaks on the next
/// version bump. "Whatever showed up during this specific run" is not, and
/// never touches an entry that existed beforehand.
#[cfg(windows)]
mod os_registration {
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_ENUMERATE_SUB_KEYS, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ, RegCloseKey, RegDeleteKeyW, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
    };

    use crate::logger;

    const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn open_uninstall(access: u32) -> Option<Key> {
        let subkey = wide(UNINSTALL_KEY);
        let mut handle: HKEY = std::ptr::null_mut();
        let rc =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut handle) };
        (rc == ERROR_SUCCESS).then(|| Key(handle))
    }

    /// Current Add/Remove Programs subkey names. Best-effort: any failure to
    /// open or enumerate the key just yields an empty set, which makes the
    /// later diff a no-op rather than an error.
    pub(super) fn uninstall_keys() -> HashSet<String> {
        let Some(key) = open_uninstall(KEY_ENUMERATE_SUB_KEYS) else {
            return HashSet::new();
        };
        let mut names = HashSet::new();
        let mut index = 0u32;
        loop {
            let mut buf = [0u16; 260];
            let mut len = buf.len() as u32;
            let rc = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                if rc != ERROR_NO_MORE_ITEMS {
                    logger::debug(
                        &format!("Uninstall key enumeration stopped early: {rc}"),
                        false,
                    );
                }
                break;
            }
            names.insert(String::from_utf16_lossy(&buf[..len as usize]));
            index += 1;
        }
        names
    }

    /// One string value of an Add/Remove Programs entry, if present.
    fn uninstall_value(name: &str, value: &str) -> Option<String> {
        let subkey = wide(&format!(r"{UNINSTALL_KEY}\{name}"));
        let value = wide(value);
        let mut buf = [0u16; 1024];
        let mut bytes = std::mem::size_of_val(&buf) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let len = (bytes as usize / 2).saturating_sub(1); // drop the NUL
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    /// Add/Remove Programs entries whose uninstaller lives under `dir`.
    pub(super) fn uninstall_keys_under(dir: &Path) -> Vec<String> {
        uninstall_keys()
            .into_iter()
            .filter(|name| {
                uninstall_value(name, "UninstallString")
                    .is_some_and(|cmd| super::uninstaller_is_under(&cmd, dir))
            })
            .collect()
    }

    /// Delete one Add/Remove Programs subkey by name. Best-effort, and safe
    /// to call on a name that no longer exists. These entries carry no
    /// subkeys of their own (only values), so a plain `RegDeleteKeyW` --
    /// which refuses to delete a key that still has children -- is enough;
    /// no recursive `RegDeleteTree` is needed.
    pub(super) fn delete_uninstall_key(name: &str) {
        let Some(key) = open_uninstall(KEY_ALL_ACCESS) else {
            return;
        };
        let sub = wide(name);
        let rc = unsafe { RegDeleteKeyW(key.0, sub.as_ptr()) };
        if rc != ERROR_SUCCESS {
            logger::debug(&format!("Could not remove Uninstall\\{name}: {rc}"), false);
        }
    }

    /// Current Start Menu top-level entries (files and folders) for this
    /// user. Best-effort: no `APPDATA` or an unreadable directory just
    /// yields an empty set.
    pub(super) fn start_menu_entries() -> HashSet<PathBuf> {
        let Ok(appdata) = std::env::var("APPDATA") else {
            return HashSet::new();
        };
        let programs = Path::new(&appdata).join(r"Microsoft\Windows\Start Menu\Programs");
        let Ok(entries) = std::fs::read_dir(&programs) else {
            return HashSet::new();
        };
        entries.filter_map(|e| e.ok()).map(|e| e.path()).collect()
    }
}

/// Whether an Add/Remove Programs `UninstallString` runs an uninstaller
/// inside `dir`. The value is a command line -- usually a quoted path, maybe
/// with arguments -- so this compares its leading executable path,
/// case-insensitively and with either slash style, as Windows would.
///
/// Outside `os_registration` so its tests run on every platform.
#[cfg_attr(not(windows), allow(dead_code))]
fn uninstaller_is_under(uninstall_string: &str, dir: &Path) -> bool {
    let command = uninstall_string.trim();
    let exe = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(""),
        None => command.split(' ').next().unwrap_or(""),
    };
    let normalize = |s: &str| s.replace('/', r"\").trim_end_matches('\\').to_lowercase();
    let dir = normalize(&dir.to_string_lossy());
    !dir.is_empty() && normalize(exe).starts_with(&format!(r"{dir}\"))
}

/// Non-Windows builds (Linux CI) never spawn a real installer `.exe`; every
/// helper is a no-op so call sites need no `#[cfg(windows)]` of their own.
#[cfg(not(windows))]
mod os_registration {
    use std::collections::HashSet;
    use std::path::PathBuf;

    pub(super) fn uninstall_keys() -> HashSet<String> {
        HashSet::new()
    }
    pub(super) fn delete_uninstall_key(_name: &str) {}
    pub(super) fn uninstall_keys_under(_dir: &std::path::Path) -> Vec<String> {
        Vec::new()
    }
    pub(super) fn start_menu_entries() -> HashSet<PathBuf> {
        HashSet::new()
    }
}

/// `BuildInstallerArguments`, returned as discrete args (the C# raw string
/// split on the same boundaries it was joined on).
fn build_installer_arguments(
    installer_path: &Path,
    target_dir: &Path,
    vendor_name: &str,
    installer_args: Option<&[String]>,
) -> Vec<String> {
    let target = target_dir.display().to_string();

    if let Some(args) = installer_args
        && !args.is_empty()
    {
        return args
            .iter()
            .map(|a| {
                a.replace("%TARGETDIR%", &target)
                    .replace("$TARGETDIR", &target)
            })
            .collect();
    }

    let file_name = installer_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let vendor = vendor_name.to_lowercase();

    if file_name.contains("miniconda") || file_name.contains("anaconda") || vendor.contains("conda")
    {
        // NSIS: /D= must be last and unquoted.
        return vec!["/S".into(), format!("/D={target}")];
    }
    if file_name.contains("rustup") || vendor.contains("rust") {
        return vec![
            "-y".into(),
            "--default-toolchain".into(),
            "stable".into(),
            "--profile".into(),
            "default".into(),
            "--no-modify-path".into(),
        ];
    }
    vec!["/S".into(), format!("/D={target}")]
}

#[cfg(test)]
mod tests {
    /// Bytes shaped like a `.lnk`: binary header, the target as ANSI and as
    /// UTF-16LE, binary trailer.
    fn fake_lnk(target: &str) -> Vec<u8> {
        let mut b = vec![0x4c, 0, 0, 0, 0x01, 0x14, 0x02, 0];
        b.extend_from_slice(target.as_bytes());
        b.push(0);
        b.extend(target.encode_utf16().flat_map(u16::to_le_bytes));
        b.extend_from_slice(&[0, 0, 0xff, 0x7f]);
        b
    }

    #[test]
    fn a_shortcut_into_the_vendor_tree_is_recognised_in_either_encoding() {
        let zed = std::path::Path::new(r"C:\tools\naner\vendor\zed");
        assert!(super::lnk_references(
            &fake_lnk(r"C:\tools\naner\vendor\zed\Zed.exe"),
            zed
        ));

        let wide_only: Vec<u8> = r"C:\TOOLS\NANER\VENDOR\ZED\Zed.exe"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(
            super::lnk_references(&wide_only, zed),
            "case-insensitive UTF-16LE"
        );

        // A sibling whose name merely starts the same is not inside `zed\`.
        assert!(!super::lnk_references(
            &fake_lnk(r"C:\tools\naner\vendor\zed-nightly\z.exe"),
            zed
        ));
        assert!(!super::lnk_references(
            &fake_lnk(r"C:\Program Files\Zed\Zed.exe"),
            zed
        ));
    }

    #[test]
    fn a_start_menu_folder_is_owned_only_when_every_shortcut_points_into_the_vendor() {
        let tmp = tempfile::tempdir().unwrap();
        let vendor = tmp.path().join("vendor").join("zed");
        // Shortcuts store Windows paths; normalize so this also holds on Linux CI.
        let target = |f: &str| vendor.join(f).to_string_lossy().replace('/', r"\");
        let owned = [vendor.clone()];

        let folder = tmp.path().join("Programs/Zed");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Zed.lnk"), fake_lnk(&target("Zed.exe"))).unwrap();
        assert!(super::shortcuts_all_point_into(&folder, &owned));

        // One shortcut elsewhere (the user's, another app's) keeps the folder.
        std::fs::write(folder.join("Mine.lnk"), fake_lnk(r"C:\Users\me\notes.exe")).unwrap();
        assert!(!super::shortcuts_all_point_into(&folder, &owned));

        // No shortcuts at all is not evidence of ownership.
        let empty = tmp.path().join("Programs/Empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(!super::shortcuts_all_point_into(&empty, &owned));

        // A top-level shortcut on its own counts too.
        let lone = tmp.path().join("Programs/Zed.lnk");
        std::fs::write(&lone, fake_lnk(&target("Zed.exe"))).unwrap();
        assert!(super::shortcuts_all_point_into(&lone, &owned));
    }

    #[test]
    fn only_entries_written_during_the_run_count_as_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let lnk = tmp.path().join("Zed.lnk");
        std::fs::write(&lnk, b"x").unwrap();
        let now = std::time::SystemTime::now();
        assert!(super::touched_since(&lnk, now));

        let later = now + std::time::Duration::from_secs(60);
        assert!(!super::touched_since(&lnk, later));
    }

    #[test]
    fn uninstaller_under_the_vendor_tree_is_recognised() {
        let vendor = std::path::Path::new(r"C:\tools\naner\vendor");
        for owned in [
            r#""C:\tools\naner\vendor\.staging\anaconda\Uninstall-Anaconda3.exe""#,
            r#""c:/tools/naner/vendor/anaconda/Uninstall-Anaconda3.exe" /S"#,
            r"C:\TOOLS\NANER\VENDOR\rust\uninstall.exe",
        ] {
            assert!(super::uninstaller_is_under(owned, vendor), "{owned}");
        }
        for foreign in [
            r#""C:\Program Files\Git\unins000.exe""#,
            r#""C:\tools\naner\vendor-other\x\u.exe""#, // sibling prefix, not a child
            r"C:\tools\naner\vendor",                   // the dir itself
            "",
        ] {
            assert!(!super::uninstaller_is_under(foreign, vendor), "{foreign}");
        }
    }

    use super::*;
    use std::io::Write;

    #[test]
    fn tar_path_strips_the_suffix_case_insensitively() {
        assert_eq!(
            tar_path_for(Path::new("/d/msys2.TAR.XZ")),
            Path::new("/d/msys2.tar")
        );
        assert_eq!(
            tar_path_for(Path::new("/d/msys2.tar.xz")),
            Path::new("/d/msys2.tar")
        );
        // No suffix: fall back to swapping the extension.
        assert_eq!(
            tar_path_for(Path::new("/d/msys2.zip")),
            Path::new("/d/msys2.tar")
        );
    }

    /// Regression: the suffix used to be located in a lowercased copy of the
    /// path, whose byte offsets drift from the original on characters like
    /// `ẞ` whose lowercase form is a different length.
    #[test]
    fn tar_path_handles_non_ascii_directories() {
        assert_eq!(
            tar_path_for(Path::new("/d/\u{1E9E}/msys2.tar.xz")),
            Path::new("/d/\u{1E9E}/msys2.tar")
        );
        assert_eq!(
            tar_path_for(Path::new("/d/\u{0130}x/msys2.TAR.xz")),
            Path::new("/d/\u{0130}x/msys2.tar")
        );
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> tempfile::NamedTempFile {
        let file = tempfile::Builder::new().suffix(".zip").tempfile().unwrap();
        {
            let mut writer = zip::ZipWriter::new(file.reopen().unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for (name, content) in entries {
                if name.ends_with('/') {
                    writer
                        .add_directory(name.trim_end_matches('/'), options)
                        .unwrap();
                } else {
                    writer.start_file(*name, options).unwrap();
                    writer.write_all(content).unwrap();
                }
            }
            writer.finish().unwrap();
        }
        file
    }

    #[test]
    fn zip_extracts_and_flattens_single_root() {
        let zip = make_zip(&[
            ("tool-1.0/", b"" as &[u8]),
            ("tool-1.0/bin/tool.exe", b"binary"),
            ("tool-1.0/readme.txt", b"hi"),
        ]);
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("tool");
        assert!(extract_archive(
            zip.path(),
            &target,
            "Tool",
            None,
            None,
            out.path(),
            false
        ));
        // Flattened: contents of tool-1.0/ hoisted into tool/.
        assert!(target.join("bin/tool.exe").is_file());
        assert!(target.join("readme.txt").is_file());
        assert!(!target.join("tool-1.0").exists());
    }

    #[test]
    fn zip_with_multiple_roots_is_not_flattened() {
        let zip = make_zip(&[("a.txt", b"a" as &[u8]), ("b/b.txt", b"b")]);
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("multi");
        assert!(extract_archive(
            zip.path(),
            &target,
            "Multi",
            None,
            None,
            out.path(),
            false
        ));
        assert!(target.join("a.txt").is_file());
        assert!(target.join("b/b.txt").is_file());
    }

    #[test]
    fn tar_xz_extracts_natively() {
        // Build a tar in memory, xz-compress it via lzma-rs, then extract.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "pkg/hello.txt", &b"hello"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut xz_bytes = Vec::new();
        lzma_rs::xz_compress(&mut std::io::Cursor::new(&tar_bytes), &mut xz_bytes).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("pkg.tar.xz");
        std::fs::write(&archive, &xz_bytes).unwrap();

        let target = dir.path().join("pkg");
        assert!(extract_archive(
            &archive,
            &target,
            "Pkg",
            None,
            None,
            dir.path(),
            false
        ));
        // Single root "pkg/" flattened away.
        assert!(target.join("hello.txt").is_file());
    }

    #[test]
    fn unsupported_extension_is_rejected() {
        let f = tempfile::Builder::new().suffix(".rar").tempfile().unwrap();
        let out = tempfile::tempdir().unwrap();
        assert!(!extract_archive(
            f.path(),
            &out.path().join("x"),
            "X",
            None,
            None,
            out.path(),
            false
        ));
    }

    #[test]
    fn installer_args_substitute_targetdir() {
        let args = build_installer_arguments(
            Path::new("setup.exe"),
            Path::new("C:\\naner\\vendor\\ruby"),
            "Ruby",
            Some(&["/silent".into(), "/dir=%TARGETDIR%".into()]),
        );
        assert_eq!(args, vec!["/silent", "/dir=C:\\naner\\vendor\\ruby"]);

        let rustup = build_installer_arguments(
            Path::new("rustup-init.exe"),
            Path::new("C:\\naner\\vendor\\rust"),
            "Rust",
            None,
        );
        assert!(rustup.contains(&"--no-modify-path".to_string()));

        let conda = build_installer_arguments(
            Path::new("Anaconda3-2026.07-1-Windows-x86_64.exe"),
            Path::new("C:\\v\\conda"),
            "Anaconda",
            None,
        );
        assert_eq!(conda, vec!["/S", "/D=C:\\v\\conda"]);
    }

    /// Reported live: `naner install anaconda` failed every attempt with
    /// "Installer exited with code 2". Anaconda's constructor-based silent
    /// installer aborts if its `/D=` target directory already exists, even
    /// empty -- and this function used to `create_dir_all` it before ever
    /// spawning the installer. A missing installer binary fails to spawn
    /// without touching the filesystem either way, so this only proves the
    /// directory-creation side effect is gone.
    #[test]
    fn run_exe_installer_does_not_precreate_the_target_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("vendor").join(".staging").join("anaconda");
        let missing_installer = tmp.path().join("does-not-exist.exe");

        let ok = run_exe_installer(
            &missing_installer,
            &target_dir,
            "Anaconda",
            None,
            tmp.path(),
            None,
        );

        assert!(!ok, "a missing installer binary should fail to spawn");
        assert!(
            !target_dir.exists(),
            "run_exe_installer must not pre-create target_dir"
        );
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn only_elevation_errors_trigger_the_extraction_fallback() {
        let os = |code| std::io::Error::from_raw_os_error(code);
        assert!(is_elevation_failure(&os(740)), "elevation required");
        assert!(is_elevation_failure(&os(5)), "access denied");
        assert!(is_elevation_failure(&os(1223)), "prompt dismissed");
        assert!(!is_elevation_failure(&os(2)), "file not found is not UAC");
        assert!(!is_elevation_failure(&std::io::Error::other("x")));
    }

    /// electron-builder NSIS (Obsidian, Orca, Paper): the app is the nested
    /// `app-64.7z`, and the installer's own scaffolding is left behind.
    #[test]
    fn an_electron_installer_yields_its_nested_app_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        touch(&scratch.join("$PLUGINSDIR/app-64.7z"));
        touch(&scratch.join("$PLUGINSDIR/app-32.7z"));
        touch(&scratch.join("$R0/Uninstall App.exe"));
        let target = tmp.path().join("app");

        let unpacked = std::cell::RefCell::new(Vec::new());
        let ok = place_installer_payload(&scratch, &target, |archive, dest| {
            unpacked.borrow_mut().push(archive.to_path_buf());
            touch(&dest.join("App.exe"));
            true
        });

        assert!(ok);
        assert_eq!(
            *unpacked.borrow(),
            vec![scratch.join("$PLUGINSDIR/app-64.7z")],
            "exactly the x64 payload is unpacked"
        );
        assert!(target.join("App.exe").is_file());
        assert!(!target.join("Uninstall App.exe").exists());
    }

    /// Zen: a 7z self-extractor whose app lives under `core\`.
    #[test]
    fn a_core_directory_installer_yields_the_core_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        touch(&scratch.join("core/zen.exe"));
        touch(&scratch.join("core/browser/omni.ja"));
        touch(&scratch.join("setup.exe"));
        let target = tmp.path().join("zen");

        assert!(place_installer_payload(&scratch, &target, |_, _| false));
        assert!(target.join("zen.exe").is_file());
        assert!(target.join("browser/omni.ja").is_file());
        assert!(
            !target.join("setup.exe").exists(),
            "setup stub stays behind"
        );
    }

    #[test]
    fn a_plain_nsis_installer_keeps_files_but_not_its_scaffolding() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        touch(&scratch.join("tool.exe"));
        touch(&scratch.join("lib/tool.dll"));
        touch(&scratch.join("$PLUGINSDIR/System.dll"));
        touch(&scratch.join("$R0/Uninstall.exe"));
        touch(&scratch.join("[NSIS].nsi"));
        let target = tmp.path().join("tool");

        assert!(place_installer_payload(&scratch, &target, |_, _| false));
        assert!(target.join("tool.exe").is_file());
        assert!(target.join("lib/tool.dll").is_file());
        assert!(!target.join("$PLUGINSDIR").exists());
        assert!(!target.join("$R0").exists());
        assert!(!target.join("[NSIS].nsi").exists());
    }

    /// Unpacking something with no executable in it is a failure, not an
    /// install of an empty shell.
    #[test]
    fn a_payload_with_no_executable_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let scratch = tmp.path().join("scratch");
        touch(&scratch.join("readme.txt"));
        touch(&scratch.join("$PLUGINSDIR/System.dll"));
        let target = tmp.path().join("empty");

        assert!(!place_installer_payload(&scratch, &target, |_, _| false));
    }

    /// Against a real installer, for when touching the layout rules. Run with
    /// `NANER_TEST_7Z=<7z.exe> NANER_TEST_INSTALLER=<setup.exe> NANER_TEST_EXPECT=<app.exe>
    /// cargo test -p naner-core live_installer_payload -- --ignored`.
    #[test]
    #[ignore = "needs a real installer and 7-Zip"]
    fn live_installer_payload_is_extracted() {
        let (Some(seven_zip), Some(installer), Some(expect)) = (
            std::env::var_os("NANER_TEST_7Z"),
            std::env::var_os("NANER_TEST_INSTALLER"),
            std::env::var_os("NANER_TEST_EXPECT"),
        ) else {
            panic!("set NANER_TEST_7Z, NANER_TEST_INSTALLER and NANER_TEST_EXPECT");
        };
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("vendor/app");

        assert!(extract_installer_payload(
            Path::new(&installer),
            &target,
            Path::new(&seven_zip)
        ));
        assert!(
            target.join(&expect).is_file(),
            "expected {} at the top of the vendor folder",
            expect.to_string_lossy()
        );
        assert!(!target.join("$PLUGINSDIR").exists());
    }

    #[test]
    fn a_failed_extraction_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("vendor/app");
        touch(&target.join("partial-from-the-installer.tmp"));
        let missing_7z = tmp.path().join("no-7z.exe");
        let installer = tmp.path().join("setup.exe");
        touch(&installer);

        assert!(!extract_installer_payload(&installer, &target, &missing_7z));
        assert!(!target.exists());
        assert!(
            !tmp.path().join("vendor/.app.installer-extract").exists(),
            "the scratch directory is cleaned up"
        );
    }
}
