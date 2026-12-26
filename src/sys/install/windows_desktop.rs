//! Desktop integration is opt-in and belongs only to the default per-user installation.
//! The receipt is outside `bin` so old uninstallers fail closed rather than orphan the links.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use winsafe::{self as win, HKEY, HTRANSACTION, RegistryValue, co, prelude::*};

use super::{
    BINARY, ENTRY_MAX, Layout, check_private_dir, copy_hashed, create_atomic, current, foreign,
    fresh_staging, hash_if_present, make_writable_and_remove, open_checked_private, read_private,
    record, release, running_exe, unrelated, windows_path, write_atomic,
};
use crate::sys::fs::{
    canonical_private_directory, check_private_handle, open_workspace_file, set_owner_only,
    windows_drive_path,
};
use crate::sys::install::{read_head, verified_manifest};
use crate::sys::lock::{self, LockOutcome};

pub(super) const RECEIPT: &str = "desktop.json";
const ASSET: &str = "cataly-windows-x64-setup.exe";
const SETUP_MAX: u64 = 16 * 1024 * 1024;
const SHORTCUT: &str = "Cataly.lnk";
const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Cataly";
// Control Panel should expose only Uninstall. Repair and updates live in Setup.
const UNINSTALL_ONLY: [&str; 2] = ["NoModify", "NoRepair"];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Shortcut {
    version: String,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    root: String,
    // A previous manager may still be running. Only remove it after publishing its successor.
    images: BTreeMap<String, String>,
    // Between the receipt and the atomic rename, either shortcut can be on disk.
    shortcuts: Vec<Shortcut>,
}

fn read_receipt(layout: &Layout) -> Result<Option<Receipt>, String> {
    let path = layout.root.join(RECEIPT);
    let Some(bytes) = read_private(&path, ENTRY_MAX).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let receipt: Receipt =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if receipt.root != root_path(layout)?
        || receipt
            .images
            .keys()
            .any(|v| release::Version::parse(v).is_none())
        || receipt
            .shortcuts
            .iter()
            .any(|s| !receipt.images.contains_key(&s.version))
    {
        return Err(format!(
            "{} is not this installation's receipt",
            path.display()
        ));
    }
    Ok(Some(receipt))
}

impl Receipt {
    fn save(&self, new: bool) -> Result<(), String> {
        let path = Path::new(&self.root).join(RECEIPT);
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() as u64 > ENTRY_MAX {
            return Err("Windows desktop registration exceeds the size limit".into());
        }
        if new {
            create_atomic(&path, &bytes)
        } else {
            write_atomic(&path, &bytes)
        }
        .map_err(|e| e.to_string())
    }

    fn values(&self, version: &str, hash: &str) -> [(&'static str, String); 8] {
        let target = manager(&self.root, version);
        [
            ("CatalySetupSHA256", hash.into()),
            ("DisplayName", "Cataly".into()),
            ("Publisher", "Cataly".into()),
            ("URLInfoAbout", "https://cataly.dev/".into()),
            ("DisplayVersion", version.into()),
            ("DisplayIcon", format!("\"{target}\",0")),
            ("InstallLocation", self.root.clone()),
            ("UninstallString", format!("\"{target}\" /uninstall")),
        ]
    }

    fn prune(&mut self, current: &str) -> Result<(), String> {
        let root = &self.root;
        let mut result = Ok(());
        self.images.retain(|version, hash| {
            if version == current || result.is_err() {
                return true;
            }
            remove_old(Path::new(&manager(root, version)), hash).map_or_else(
                |e| {
                    result = Err(e);
                    true
                },
                |removed| !removed,
            )
        });
        result
    }
}

fn manager(root: &str, version: &str) -> String {
    format!(r"{root}\bin\cataly-setup-{version}.exe")
}

fn remove_old(path: &Path, hash: &str) -> Result<bool, String> {
    let Some(actual) = hash_if_present(path, SETUP_MAX)? else {
        return Ok(true);
    };
    if actual != hash {
        return Err(foreign(path));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        // A mapped manager is still owned and will be retried on the next repair or upgrade.
        Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 1224)) => Ok(false),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

// Use an ordinary, absolute local path for both IShellLink and the quoted REG_SZ command.
// Do not allow environment expansion or a path with a second interpretation by the shell.
fn root_path(layout: &Layout) -> Result<String, String> {
    let root = canonical_private_directory(&layout.root).map_err(|e| e.to_string())?;
    root.to_str()
        .and_then(windows_drive_path)
        .filter(|root| !root.contains('%'))
        .map(str::to_owned)
        .ok_or_else(|| "the program folder cannot be a Windows shortcut target".into())
}

struct Desktop<'a> {
    shortcut: PathBuf,
    key: &'a str,
}

fn user_desktop(layout: &Layout, programs: co::KF) -> Result<Desktop<'static>, String> {
    let folder = |id, flags| {
        win::SHGetKnownFolderPath(id, flags, None)
            .map(PathBuf::from)
            .map_err(|e| format!("Cannot find the Windows user folder: {e}"))
    };
    let default = folder(&co::KNOWNFOLDERID::LocalAppData, co::KF::DEFAULT)?.join("Cataly");
    let actual = fs::canonicalize(&layout.root).map_err(|e| e.to_string())?;
    if fs::canonicalize(default).ok() != Some(actual) {
        return Err("Windows registration requires your default LocalAppData folder".into());
    }
    Ok(Desktop {
        shortcut: folder(&co::KNOWNFOLDERID::Programs, programs)?.join(SHORTCUT),
        key: KEY,
    })
}

fn registry_error(e: co::ERROR) -> String {
    format!("Windows Installed apps: {e}")
}

impl Desktop<'_> {
    // Never inspect or resolve a foreign .lnk through the shell. Check its exact bytes.
    fn shortcut(&self, receipt: &Receipt) -> Result<Option<String>, String> {
        let hash = hash_if_present(&self.shortcut, ENTRY_MAX)?;
        if let Some(hash) = &hash
            && !receipt.shortcuts.iter().any(|s| s.sha256 == *hash)
        {
            return Err(foreign(&self.shortcut));
        }
        Ok(hash)
    }

    // The registry transaction covers the ownership check as well as the change. Don't
    // delete a tree or even a single value belonging to a different application.
    fn check_key(&self, key: &HKEY, receipt: &Receipt) -> Result<(), String> {
        let conflict = || {
            format!(
                "HKCU\\{} is not Cataly's registration; left unchanged",
                self.key
            )
        };
        let (mut subkeys, mut values, mut max_len) = (0, 0, 0);
        key.RegQueryInfoKey(
            None,
            Some(&mut subkeys),
            None,
            None,
            Some(&mut values),
            None,
            Some(&mut max_len),
            None,
            None,
        )
        .map_err(registry_error)?;
        if subkeys != 0 || max_len > 4096 {
            return Err(conflict());
        }
        let Ok(RegistryValue::Sz(version)) = key.RegQueryValueEx(Some("DisplayVersion")) else {
            return Err(conflict());
        };
        let hash = receipt.images.get(&version).ok_or_else(conflict)?;
        let mut found = 0;
        for (name, want) in receipt.values(&version, hash) {
            match key.RegQueryValueEx(Some(name)) {
                Ok(RegistryValue::Sz(value)) if value == want => found += 1,
                Err(co::ERROR::FILE_NOT_FOUND) if name != "CatalySetupSHA256" => {}
                _ => return Err(conflict()),
            }
        }
        for name in UNINSTALL_ONLY {
            match key.RegQueryValueEx(Some(name)) {
                Ok(RegistryValue::Dword(1)) => found += 1,
                Err(co::ERROR::FILE_NOT_FOUND) => {}
                _ => return Err(conflict()),
            }
        }
        if found != values {
            return Err(conflict());
        }
        Ok(())
    }

    fn register(
        &self,
        layout: &Layout,
        source: &Path,
        version: &str,
        hash: &str,
        stage: &Path,
    ) -> Result<(), String> {
        let old = read_receipt(layout)?;
        let new = old.is_none();
        let mut receipt = match old {
            Some(receipt) => receipt,
            None => Receipt {
                root: root_path(layout)?,
                images: BTreeMap::new(),
                shortcuts: Vec::new(),
            },
        };
        let target = manager(&receipt.root, version);
        let path = Path::new(&target);
        if target.encode_utf16().count() >= 260 {
            return Err("the Windows shortcut target exceeds MAX_PATH".into());
        }
        let previous = receipt.images.get(version);
        let existing = match open_workspace_file(path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{target}: {e}")),
        };
        if previous.is_some_and(|old| old != hash) || (existing.is_some() && previous.is_none()) {
            return Err(foreign(path));
        }
        let shortcut = self.shortcut(&receipt)?;
        let transaction = HTRANSACTION::CreateTransaction(None, None, None, "Register Cataly")
            .map_err(registry_error)?;
        let (key, disposition) = HKEY::CURRENT_USER
            .RegCreateKeyTransacted(
                self.key,
                None,
                co::REG_OPTION::NON_VOLATILE,
                co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
                None,
                &transaction,
            )
            .map_err(registry_error)?;
        if disposition == co::REG_DISPOSITION::OPENED_EXISTING_KEY {
            self.check_key(&key, &receipt)?;
        }
        // Keep a no-write, no-delete handle to the checked image until both links commit.
        let image = if let Some(file) = existing {
            file
        } else {
            let staged = stage.join(ASSET);
            if copy_hashed(source, &staged, SETUP_MAX)? != hash {
                return Err(format!("{ASSET} does not match its signed SHA-256"));
            }
            release::check_format(&read_head(&staged)?)?;
            receipt.images.insert(version.into(), hash.into());
            receipt.save(new)?;
            atomicwrites::move_atomic(&staged, path).map_err(|e| format!("{target}: {e}"))?;
            open_workspace_file(path).map_err(|e| format!("{target}: {e}"))?
        };
        check_private_handle(&image).map_err(|e| format!("{target}: {e}"))?;
        if super::hash_file(path, &image, SETUP_MAX)? != hash {
            return Err(foreign(path));
        }
        receipt
            .shortcuts
            .retain(|s| Some(&s.sha256) == shortcut.as_ref());
        if !receipt.shortcuts.iter().any(|s| s.version == version) {
            self.publish_link(&mut receipt, stage, version, &target, shortcut.as_deref())?;
        }
        for (name, value) in receipt.values(version, hash) {
            key.RegSetValueEx(Some(name), RegistryValue::Sz(value))
                .map_err(registry_error)?;
        }
        for name in UNINSTALL_ONLY {
            key.RegSetValueEx(Some(name), RegistryValue::Dword(1))
                .map_err(registry_error)?;
        }
        transaction.CommitTransaction().map_err(registry_error)?;
        receipt.prune(version)?;
        receipt.save(false)
    }

    fn publish_link(
        &self,
        receipt: &mut Receipt,
        stage: &Path,
        version: &str,
        target: &str,
        previous: Option<&str>,
    ) -> Result<(), String> {
        let temp = stage.join(SHORTCUT);
        let name = temp
            .to_str()
            .and_then(windows_drive_path)
            .ok_or("invalid shortcut path")?;
        save_shortcut(name, target)
            .map_err(|e| format!("Cannot create the Start shortcut: {e}"))?;
        set_owner_only(&temp).map_err(|e| e.to_string())?;
        let sha256 =
            hash_if_present(&temp, ENTRY_MAX)?.ok_or("Windows did not save the shortcut")?;
        receipt.shortcuts.push(Shortcut {
            version: version.into(),
            sha256,
        });
        receipt.save(false)?;
        if previous.is_some() {
            if self.shortcut(receipt)?.as_deref() != previous {
                return Err(foreign(&self.shortcut));
            }
            atomicwrites::replace_atomic(&temp, &self.shortcut)
        } else {
            atomicwrites::move_atomic(&temp, &self.shortcut)
        }
        .map_err(|e| format!("{}: {e}", self.shortcut.display()))?;
        receipt.shortcuts.retain(|s| s.version == version);
        Ok(())
    }

    fn unregister(&self, receipt: &Receipt, apply: bool) -> Result<(), String> {
        let transaction = HTRANSACTION::CreateTransaction(None, None, None, "Unregister Cataly")
            .map_err(registry_error)?;
        let key = HKEY::CURRENT_USER.RegOpenKeyTransacted(
            self.key,
            co::REG_OPTION::default(),
            co::KEY::QUERY_VALUE,
            &transaction,
        );
        match key {
            Ok(key) => {
                self.check_key(&key, receipt)?;
                if apply {
                    HKEY::CURRENT_USER
                        .RegDeleteKeyTransacted(self.key, co::KEY::WOW64_64KEY, &transaction)
                        .map_err(registry_error)?;
                }
            }
            Err(co::ERROR::FILE_NOT_FOUND) => {}
            Err(error) => return Err(registry_error(error)),
        }
        if self.shortcut(receipt)?.is_some() && apply {
            fs::remove_file(&self.shortcut)
                .map_err(|e| format!("{}: {e}", self.shortcut.display()))?;
        }
        if apply {
            transaction.CommitTransaction().map_err(registry_error)?;
        }
        Ok(())
    }
}

fn save_shortcut(path: &str, target: &str) -> win::HrResult<()> {
    let _com = win::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE)?;
    let link = win::CoCreateInstance::<win::IShellLink>(
        &co::CLSID::ShellLink,
        None::<&win::IUnknown>,
        co::CLSCTX::INPROC_SERVER,
    )?;
    link.SetPath(target)?;
    link.SetDescription("Cataly Setup")?;
    link.QueryInterface::<win::IPersistFile>()?
        .Save(Some(path), true)
}

/// Only the owner-authorized Setup protocol calls this, from the staged signed CLI. Trust
/// neither its directory nor the active pointer as authority to register an executable.
pub(crate) fn register_setup(repair_path: bool) -> Result<(), String> {
    let exe = running_exe()?;
    let from = exe.parent().ok_or("missing Setup assets directory")?;
    let sums = verified_manifest(from)?;
    let version = sums.version()?;
    let hash = sums.one(ASSET)?;
    let layout = super::layout(None)?;
    if !super::native_root(&layout, false)? || super::entries(&layout)?.is_none() {
        return Err("install Cataly before registering its Windows shortcuts".into());
    }
    let LockOutcome::Acquired(_lock) = lock::acquire(&layout.lock()).map_err(|e| e.to_string())?
    else {
        return Err("an installation is in progress; retry Setup when it finishes".into());
    };
    super::check_links(&layout)?;
    let active = record(&layout, &version)?;
    if version != release::VERSION
        || current(&layout)?.as_deref() != Some(version.as_str())
        || active.binary_sha256 != sums.one(&release::binary_asset(&version))?
        || active.extension_sha256 != sums.one(&release::extension_asset(&version))?
    {
        return Err("the signed Setup release does not match the installed version".into());
    }
    super::verify_files(&layout, &active)?;
    check_private_dir(&layout.root.join("bin")).map_err(|e| e.to_string())?;
    let desktop = user_desktop(&layout, co::KF::CREATE)?;
    let stage = fresh_staging(&layout, "desktop")?;
    let result = desktop.register(&layout, &from.join(ASSET), &version, hash, &stage);
    make_writable_and_remove(&stage)?;
    result?;
    if repair_path
        && open_checked_private(&layout.root.join(windows_path::RECEIPT))
            .map_err(|e| e.to_string())?
            .is_some()
    {
        windows_path::register_user_path(&layout)?;
    }
    Ok(())
}

/// Never let the deferred folder deletion sweep up an unrelated executable or document.
pub(super) fn check_bin(layout: &Layout, approve: &mut dyn FnMut(&[&str])) -> Result<(), String> {
    let bin = layout.root.join("bin");
    check_private_dir(&bin).map_err(|e| e.to_string())?;
    let receipt = read_receipt(layout)?;
    for entry in fs::read_dir(&bin).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| unrelated(&entry.path()))?;
        if name == BINARY {
            approve(&["bin", name]);
            continue;
        }
        let expected = name
            .strip_prefix("cataly-setup-")
            .and_then(|n| n.strip_suffix(".exe"))
            .and_then(|v| receipt.as_ref()?.images.get(v))
            .ok_or_else(|| unrelated(&entry.path()))?;
        if hash_if_present(&entry.path(), SETUP_MAX)?.as_ref() != Some(expected) {
            return Err(foreign(&entry.path()));
        }
        approve(&["bin", name]);
    }
    Ok(())
}

pub(super) fn unregister(layout: &Layout, apply: bool) -> Result<(), String> {
    let Some(receipt) = read_receipt(layout)? else {
        return Ok(());
    };
    user_desktop(layout, co::KF::DONT_VERIFY)?.unregister(&receipt, apply)
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::*;
    use crate::sys::fs::ensure_private_dir;
    use crate::sys::fs::tests::{Scratch, scratch};

    // Never consult the user's Programs folder or the real Installed apps key.
    struct Fixture {
        dir: Scratch,
        layout: Layout,
        key: String,
        hash: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = scratch("windows-desktop");
            let root = dir.join("owner & tools");
            ensure_private_dir(&root.join("bin")).unwrap();
            let layout = Layout {
                command: root.join("bin").join(BINARY),
                root,
                extension: dir.join("cataly.ts"),
                package: None,
            };
            // A real x64 PE for the shell link; neither the source nor the copy is launched.
            let source = PathBuf::from(win::GetSystemDirectory().unwrap()).join("where.exe");
            let hash = copy_hashed(&source, &dir.join(ASSET), SETUP_MAX).unwrap();
            Self {
                dir,
                layout,
                key: format!(
                    r"Software\Cataly-test-desktop-{}-{}",
                    std::process::id(),
                    crate::sys::unique_stem()
                ),
                hash,
            }
        }

        fn desktop(&self) -> Desktop<'_> {
            Desktop {
                shortcut: self.dir.join(SHORTCUT),
                key: &self.key,
            }
        }

        fn register(&self, version: &str) -> Result<(), String> {
            let stage = fresh_staging(&self.layout, "desktop")?;
            let result = self.desktop().register(
                &self.layout,
                &self.dir.join(ASSET),
                version,
                &self.hash,
                &stage,
            );
            make_writable_and_remove(&stage)?;
            result
        }

        fn key(&self) -> win::SysResult<win::guard::RegCloseKeyGuard> {
            HKEY::CURRENT_USER.RegOpenKeyEx(
                Some(&self.key),
                co::REG_OPTION::default(),
                co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
            )
        }

        fn remove(&self) -> Result<(), String> {
            check_bin(&self.layout, &mut |_| {})?;
            let receipt = read_receipt(&self.layout)?.unwrap();
            self.desktop().unregister(&receipt, true)
        }

        fn check_target(&self, version: &str) {
            let root = root_path(&self.layout).unwrap();
            let target = format!(r"{root}\bin\cataly-setup-{version}.exe");
            let _com = win::CoInitializeEx(co::COINIT::APARTMENTTHREADED).unwrap();
            let link = win::CoCreateInstance::<win::IShellLink>(
                &co::CLSID::ShellLink,
                None::<&win::IUnknown>,
                co::CLSCTX::INPROC_SERVER,
            )
            .unwrap();
            let shortcut = self.desktop().shortcut;
            link.QueryInterface::<win::IPersistFile>()
                .unwrap()
                .Load(shortcut.to_str().unwrap(), co::STGM::READ)
                .unwrap();
            assert_eq!(link.GetPath(None, co::SLGP::default()).unwrap(), target);
            assert_eq!(link.GetArguments().unwrap(), "");
            let key = self.key().unwrap();
            assert!(matches!(
                key.RegQueryValueEx(Some("UninstallString")),
                Ok(RegistryValue::Sz(cmd)) if cmd == format!("\"{target}\" /uninstall")
            ));
            assert!(matches!(
                key.RegQueryValueEx(Some("DisplayVersion")),
                Ok(RegistryValue::Sz(value)) if value == version
            ));
            for name in ["NoModify", "NoRepair"] {
                assert!(matches!(
                    key.RegQueryValueEx(Some(name)),
                    Ok(RegistryValue::Dword(1))
                ));
            }
            assert!(matches!(
                key.RegQueryValueEx(Some("NoRemove")),
                Err(co::ERROR::FILE_NOT_FOUND)
            ));
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = HKEY::CURRENT_USER.RegDeleteKey(&self.key);
        }
    }

    #[test]
    fn repairs_and_upgrades_leave_the_running_manager_in_place() {
        let f = Fixture::new();
        f.register("1.0.0").unwrap();
        f.check_target("1.0.0");
        let old = f.layout.root.join("bin/cataly-setup-1.0.0.exe");
        fs::remove_file(&old).unwrap();
        f.register("1.0.0").unwrap();
        assert_eq!(
            hash_if_present(&old, SETUP_MAX).unwrap().as_ref(),
            Some(&f.hash)
        );
        let in_use = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&old)
            .unwrap();
        fs::remove_file(f.desktop().shortcut).unwrap();
        f.register("1.0.0").unwrap();
        f.check_target("1.0.0");
        f.register("2.0.0").unwrap();
        f.check_target("2.0.0");
        assert!(old.is_file());
        drop(in_use);
        f.register("2.0.0").unwrap();
        assert!(!old.exists());
        f.remove().unwrap();
        f.remove().unwrap();
        assert!(!f.desktop().shortcut.exists());
        assert!(matches!(f.key(), Err(co::ERROR::FILE_NOT_FOUND)));
    }

    #[test]
    fn a_setup_asset_changed_after_download_is_not_published() {
        let f = Fixture::new();
        write_atomic(&f.dir.join(ASSET), b"changed during activation").unwrap();
        let error = f.register("1.0.0").unwrap_err();
        assert!(error.contains("signed SHA-256"), "{error}");
        assert!(!f.layout.root.join("bin/cataly-setup-1.0.0.exe").exists());
        assert!(!f.desktop().shortcut.exists());
        assert!(matches!(f.key(), Err(co::ERROR::FILE_NOT_FOUND)));
    }

    #[test]
    fn registration_and_removal_preserve_unowned_shortcuts_files_and_registry_edits() {
        let f = Fixture::new();
        let shortcut = f.desktop().shortcut;
        create_atomic(&shortcut, b"other application").unwrap();
        assert!(f.register("1.0.0").is_err());
        assert_eq!(fs::read(&shortcut).unwrap(), b"other application");
        assert!(matches!(f.key(), Err(co::ERROR::FILE_NOT_FOUND)));
        fs::remove_file(&shortcut).unwrap();

        let target = f.layout.root.join("bin/cataly-setup-1.0.0.exe");
        create_atomic(&target, b"unrelated").unwrap();
        assert!(f.register("1.0.0").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"unrelated");
        fs::remove_file(&target).unwrap();
        f.register("1.0.0").unwrap();

        let notes = f.layout.root.join("bin/notes");
        create_atomic(&notes, b"keep").unwrap();
        assert!(f.remove().is_err());
        assert_eq!(fs::read(&notes).unwrap(), b"keep");
        fs::remove_file(&notes).unwrap();

        let in_use = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&shortcut)
            .unwrap();
        assert!(f.remove().is_err());
        drop(in_use);
        f.check_target("1.0.0");

        write_atomic(&shortcut, b"replaced").unwrap();
        assert!(f.remove().is_err());
        assert_eq!(fs::read(&shortcut).unwrap(), b"replaced");
        fs::remove_file(&shortcut).unwrap();
        f.register("1.0.0").unwrap();

        f.key()
            .unwrap()
            .RegSetValueEx(Some("UninstallString"), RegistryValue::Sz("foreign".into()))
            .unwrap();
        assert!(f.register("2.0.0").is_err());
        assert!(f.remove().is_err());
        assert!(shortcut.is_file());
        assert!(matches!(
            f.key().unwrap().RegQueryValueEx(Some("UninstallString")),
            Ok(RegistryValue::Sz(cmd)) if cmd == "foreign"
        ));
    }
}
