//! The installed CLI authorizes the names. Downloaded Setup can finish that same list
//! without running an image out of a half-removed folder or inspecting a new installation.

use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use cigar_windows_ipc::{PrivateStorageDirectory, open_owner_only_credential_file};
use winsafe::{HFILE, co};

pub(super) const PLAN_MAX: u64 = 32_000;

pub(super) fn destination(root: &Path, plan: &str) -> Result<PathBuf, String> {
    let token = plan.split('|').next().unwrap_or_default();
    if token.is_empty()
        || token.len() > 256
        || !token.bytes().all(|c| c.is_ascii_digit() || c == b'-')
    {
        return Err("Invalid Windows removal receipt".into());
    }
    let dest = root.with_file_name(format!(".cataly-retired-{token}"));
    if dest == root {
        return Err("Cannot retire a program folder onto itself".into());
    }
    Ok(dest)
}

// Moving a directory on this NTFS volume preserves its file ID. Keep it in the
// token so the very last delete can be resumed without trusting a reused name.
pub(super) fn new_token(root: &Path, stem: &str) -> Result<String, String> {
    let (handle, _) = HFILE::CreateFile(
        root.to_str().ok_or("Invalid program directory name")?,
        co::GENERIC::READ,
        Some(co::FILE_SHARE::READ | co::FILE_SHARE::WRITE | co::FILE_SHARE::DELETE),
        None,
        co::DISPOSITION::OPEN_EXISTING,
        co::FILE_ATTRIBUTE::NORMAL,
        Some(co::FILE_FLAG::BACKUP_SEMANTICS | co::FILE_FLAG::OPEN_REPARSE_POINT),
        None,
        None,
    )
    .map_err(|e| e.to_string())?;
    let info = handle
        .GetFileInformationByHandle()
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "{stem}-{}-{}",
        info.dwVolumeSerialNumber,
        info.nFileIndex()
    ))
}

// A non-empty stack still contains '|' and cannot match this token.
fn exhausted_stem(plan: &str) -> Option<&str> {
    let (prefix, index) = plan.rsplit_once('-')?;
    let (stem, volume) = prefix.rsplit_once('-')?;
    let (millis, counter) = stem.split_once('-')?;
    millis.parse::<i64>().ok()?;
    counter.parse::<u64>().ok()?;
    volume.parse::<u32>().ok()?;
    index.parse::<u64>().ok()?;
    Some(stem)
}

fn verify_retired(path: &Path, plan: &str) -> Result<(), String> {
    let directory = PrivateStorageDirectory::open(path, false).map_err(|e| e.to_string())?;
    if let Some(stem) = exhausted_stem(plan) {
        // The helper can die between the last two deletes, and a later recovery
        // can itself be interrupted. Only finish a prefix of this exact token on
        // the same pinned, otherwise empty directory. Never replace a file.
        if new_token(directory.path(), stem)? != plan {
            return Err("The retired program directory was replaced.".into());
        }
        for entry in fs::read_dir(directory.path()).map_err(|e| e.to_string())? {
            if entry.map_err(|e| e.to_string())?.file_name() != "uninstalling" {
                return Err("Unexpected file in the retired program directory.".into());
            }
        }
        let (mut file, _, _) = directory
            .open_or_create_file("uninstalling")
            .map_err(|e| e.to_string())?;
        let mut prefix = String::new();
        (&mut file)
            .take(plan.len() as u64 + 1)
            .read_to_string(&mut prefix)
            .map_err(|e| e.to_string())?;
        let remaining = plan
            .strip_prefix(&prefix)
            .ok_or("The retired program folder does not match its receipt.")?;
        return file
            .write_all(remaining.as_bytes())
            .map_err(|e| e.to_string());
    }
    let marker = read_receipt(&directory.path().join("uninstalling"), 256)?;
    if plan.split('|').next() != Some(marker.as_str()) {
        return Err("The retired program folder does not match its receipt.".into());
    }
    Ok(())
}

fn read_receipt(path: &Path, limit: u64) -> Result<String, String> {
    let mut text = String::new();
    open_owner_only_credential_file(path)
        .and_then(|file| file.take(limit + 1).read_to_string(&mut text))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() as u64 > limit {
        return Err(format!("{} is not an uninstall receipt", path.display()));
    }
    Ok(text)
}

// Never search for old installations. Only the private ticket for this exact prefix
// and a second, matching private tombstone can authorize a post-move retry.
pub(super) fn pending(root: &Path) -> Result<Option<(String, bool)>, String> {
    let ticket = root.with_added_extension("uninstalling");
    if fs::symlink_metadata(&ticket).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Ok(None);
    }
    // The ACL reader requires a canonical parent, including the verbatim drive
    // prefix and expanded 8.3 names. Never resolve a junction or the ticket itself.
    let parent = ticket.parent().ok_or("the install has no parent folder")?;
    for dir in parent.ancestors() {
        let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(format!("{} is a Windows reparse point", dir.display()));
        }
    }
    let ticket = parent
        .canonicalize()
        .map_err(|e| e.to_string())?
        .join(ticket.file_name().ok_or("missing removal ticket name")?);
    let plan = read_receipt(&ticket, PLAN_MAX)?;
    let dest = destination(root, &plan)?;
    let moved = !fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == ErrorKind::NotFound);
    if moved {
        verify_retired(&dest, &plan)?;
    } else if exhausted_stem(&plan).is_some()
        && fs::symlink_metadata(root.join("uninstalling"))
            .is_err_and(|e| e.kind() == ErrorKind::NotFound)
    {
        // The helper can die between its last directory delete and Remove-Ticket.
        // Claim the vacant destination just like Remove-Ticket: only one finisher
        // can compare and unlink the ticket, even if a reinstall is removed next.
        let _guard = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(0x0400_0000) // FILE_FLAG_DELETE_ON_CLOSE
            .open(&dest)
            .map_err(|e| format!("{}: {e}", dest.display()))?;
        if fs::symlink_metadata(&ticket).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
            return Ok(None);
        }
        if read_receipt(&ticket, 256)? != plan {
            return Err("The Windows removal receipt changed during cleanup.".into());
        }
        fs::remove_file(&ticket).map_err(|e| format!("{}: {e}", ticket.display()))?;
        return Ok(None);
    }
    Ok(Some((plan, moved)))
}

pub(super) fn command(
    root: &Path,
    plan: &str,
    moved: bool,
    notify: bool,
) -> Result<Command, String> {
    let dest = destination(root, plan)?;
    let system = PathBuf::from(winsafe::GetSystemDirectory().map_err(|e| e.to_string())?);
    let mut command = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"));
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            SCRIPT,
        ])
        .env_clear()
        .env(
            "SystemRoot",
            system
                .parent()
                .ok_or("Windows system directory has no parent")?,
        )
        .env("CATALY_RETIRE_ROOT", root)
        .env("CATALY_RETIRE_DEST", dest)
        .env("CATALY_RETIRE_PLAN", plan)
        .env(
            "CATALY_RETIRE_FILE",
            root.with_added_extension("uninstalling"),
        )
        .env("CATALY_RETIRE_MOVED", if moved { "1" } else { "0" })
        .env("CATALY_NOTIFY_REMOVAL", if notify { "1" } else { "0" })
        .current_dir(root.parent().ok_or("the install has no parent folder")?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    Ok(command)
}

// The private sibling receipt is a stack: token|parent|child. Pop a name only after
// deleting it. A second helper must acquire the same exclusive file and see the exact
// receipt it checked. The token inside the moved directory is independent of the stack.
const SCRIPT: &str = r"
$ErrorActionPreference = 'Stop'
function Is-Directory([string] $path) {
    $attributes = [IO.File]::GetAttributes($path)
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Unexpected link' }
    return [bool]($attributes -band [IO.FileAttributes]::Directory)
}
function Assert-Parents([string] $path) {
    $parent = [IO.Path]::GetDirectoryName($path)
    if ($parent) {
        Assert-Parents $parent
        if (-not (Is-Directory $parent)) { throw 'Unexpected parent' }
    }
}
function Assert-Tree([string] $folder) {
    foreach ($path in [IO.Directory]::EnumerateFileSystemEntries($folder)) {
        $relative = $path.Substring($root.Length + 1)
        if ($relative -ceq 'uninstalling') { continue }
        if (-not $allowed.Contains($relative)) { throw 'Unexpected program entry' }
        if (Is-Directory $path) {
            Assert-Tree $path
        } elseif (-not $moved) {
            [IO.File]::Open($path, 'Open', 'ReadWrite', 'None').Dispose()
        }
        [void]$present.Add($relative)
    }
}
function Assert-Owner {
    Assert-Parents $root
    if (-not (Is-Directory $root) -or (Is-Directory $marker) -or
        [IO.File]::ReadAllText($marker) -cne $names[0]) { throw 'Wrong removal receipt' }
}
function Remove-Ticket {
    Assert-Parents $ticket
    # Serialize the final comparison and delete with a fresh Setup's pending check.
    # The other six-argument constructor takes a Boolean, not FileOptions.
    $guard = [IO.FileStream]::new($dest, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None, 1, [IO.FileOptions]::DeleteOnClose)
    try {
        if ((Is-Directory $ticket) -or [IO.File]::ReadAllText($ticket) -cne $names[0]) { return $false }
        [IO.File]::Delete($ticket)
        return $true
    } catch [IO.FileNotFoundException] { return $true }
    finally { $guard.Dispose() }
}
function Remove-Program([int] $attempts) {
    $root = $env:CATALY_RETIRE_ROOT.TrimEnd([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
    $dest = $env:CATALY_RETIRE_DEST
    $ticket = $env:CATALY_RETIRE_FILE
    [string[]]$names = $env:CATALY_RETIRE_PLAN.Split('|')
    $next = $names.Length - 1
    $allowed = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    for ($n = 1; $n -le $next; $n++) { [void]$allowed.Add($names[$n]) }
    $present = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $moved = $env:CATALY_RETIRE_MOVED -eq '1'
    $finished = $false
    Assert-Parents $ticket
    if (Is-Directory $ticket) { return $false }
    $file = [IO.File]::Open($ticket, 'Open', 'ReadWrite', 'None')
    try {
        $reader = [IO.StreamReader]::new($file, [Text.Encoding]::UTF8, $false, 1024, $true)
        try { if ($reader.ReadToEnd() -cne $env:CATALY_RETIRE_PLAN) { return $false } }
        finally { $reader.Dispose() }
        for ($i = 0; $i -lt $attempts; $i++) {
            try {
                if ($finished) { return (Remove-Ticket) }
                if (-not $moved) {
                    $marker = [IO.Path]::Combine($root, 'uninstalling')
                    Assert-Owner
                    $present.Clear()
                    Assert-Tree $root
                    Assert-Owner
                    [IO.Directory]::Move($root, $dest)
                    $moved = $true
                }
                $root = $dest
                $marker = [IO.Path]::Combine($root, 'uninstalling')
                Assert-Owner
                $present.Clear()
                Assert-Tree $root
                while ($next -gt 0) {
                    $relative = $names[$next]
                    # Only paths seen in this tree are addressable, never arbitrary receipt text.
                    if ($present.Contains($relative)) {
                        $path = $root
                        foreach ($part in $relative.Split('\')) {
                            if (-not (Is-Directory $path)) { throw 'Unexpected file' }
                            $path = [IO.Path]::Combine($path, $part)
                        }
                        if (Is-Directory $path) { [IO.Directory]::Delete($path) }
                        else { [IO.File]::Delete($path) }
                    }
                    [void]$allowed.Remove($relative)
                    $file.SetLength($file.Length - 1 - [Text.Encoding]::UTF8.GetByteCount($relative))
                    $next--
                }
                Assert-Owner
                [IO.File]::Delete($marker)
                try { [IO.Directory]::Delete($root) }
                catch {
                    # A directory handle can prevent just the last delete. Restore the token
                    # without replacing a late arrival so the same empty stack can retry.
                    if (Is-Directory $root) {
                        $guard = [IO.File]::Open($marker, 'CreateNew', 'Write', 'None')
                        try { $guard.Write([Text.Encoding]::ASCII.GetBytes($names[0]), 0, $names[0].Length) }
                        finally { $guard.Dispose() }
                    }
                    throw
                }
                $finished = $true
                $file.Dispose()
                return (Remove-Ticket)
            } catch [IO.IOException] {
                [Threading.Thread]::Sleep(250)
            } catch [UnauthorizedAccessException] {
                [Threading.Thread]::Sleep(250)
            }
        }
        return $false
    } finally { $file.Dispose() }
}
function Invoke-Removal([int] $attempts = 80) {
    $ok = $false
    try { $ok = Remove-Program $attempts } catch { $ok = $false }
    if ($env:CATALY_NOTIFY_REMOVAL -eq '1') {
        $ko = [Globalization.CultureInfo]::CurrentCulture.TwoLetterISOLanguageName -eq 'ko'
        if ($ok) {
            $message = if ($ko) { 'Cataly를 제거했어요.' } else { 'Cataly has been uninstalled.' }
            $icon = 64
        } else {
            $message = if ($ko) { '제거가 끝나지 않았어요. 다른 Cataly 창을 닫고 다운로드한 설치 파일을 다시 열어 제거를 마치세요.' }
                       else { 'Removal did not finish. Close other Cataly windows and reopen the downloaded Setup to finish removal.' }
            $icon = 48
        }
        $shell = [Activator]::CreateInstance([type]::GetTypeFromProgID('WScript.Shell'))
        [void]$shell.Popup($message, 60, 'Cataly', $icon)
    }
    if (-not $ok) { exit 1 }
}
Invoke-Removal";
