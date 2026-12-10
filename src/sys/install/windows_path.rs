//! The native installer manages only HKCU\Environment\Path. Activation and repair leave it alone.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use winsafe::{HKEY, HTRANSACTION, RegistryValue, co};

use super::Layout;
use crate::sys::fs::{read_private, write_atomic};

const ENVIRONMENT: &str = "Environment";
const PATH: &str = "Path";
// Kept apart from entrypoints.json: rebuilding a facade or switching versions must not reset
// PATH ownership. Older uninstallers refuse to delete program folders with unknown entries.
pub(super) const RECEIPT: &str = "user-path.json";
const RECEIPT_MAX: u64 = 512 * 1024;
const PATH_LIMIT: usize = 32_767; // UTF-16 units, including the terminator.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PathValue {
    text: String,
    expandable: bool,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    entry: String,
    created_value: bool,
    // The complete prior value is needed only until the registry transaction commits.
    // A pending transaction with no previous Path also needs to survive a crash.
    state: State,
}

#[derive(Serialize, Deserialize)]
enum State {
    Pending(Option<PathValue>),
    Added,
}

fn key_error(e: co::ERROR) -> String {
    format!(r"HKCU\Environment\Path: {e}")
}

fn value(key: &HKEY) -> Result<Option<PathValue>, String> {
    match key.RegQueryValueEx(Some(PATH)) {
        Ok(RegistryValue::Sz(text)) if !text.starts_with("PARSING ERROR: ") => {
            Ok(Some(PathValue {
                text,
                expandable: false,
            }))
        }
        Ok(RegistryValue::ExpandSz(text)) if !text.starts_with("PARSING ERROR: ") => {
            Ok(Some(PathValue {
                text,
                expandable: true,
            }))
        }
        Err(co::ERROR::FILE_NOT_FOUND) => Ok(None),
        Ok(_) => Err(
            r"HKCU\Environment\Path is not a valid REG_SZ or REG_EXPAND_SZ; left unchanged".into(),
        ),
        Err(e) => Err(key_error(e)),
    }
}

fn write_value(key: &HKEY, value: PathValue) -> Result<(), String> {
    // WinSafe leaves WString::from_str("") unallocated but passes a two-byte length to
    // RegSetValueExW. A literal NUL allocates the UTF-16 terminator without changing the value.
    let text = if value.text.is_empty() {
        "\0".into()
    } else {
        value.text
    };
    let data = if value.expandable {
        RegistryValue::ExpandSz(text)
    } else {
        RegistryValue::Sz(text)
    };
    key.RegSetValueEx(Some(PATH), data).map_err(key_error)
}

fn plain(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or("the command directory is not valid Unicode")?;
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        Ok(format!(r"\\{unc}"))
    } else {
        Ok(text.strip_prefix(r"\\?\").unwrap_or(text).to_owned())
    }
}

fn command_entry(layout: &Layout) -> Result<String, String> {
    // Canonicalize the root, not the facade: an installation can still be uninstalled after
    // its command directory has been deleted. Ensure the ordinary spelling can name that root.
    let root =
        fs::canonicalize(&layout.root).map_err(|e| format!("{}: {e}", layout.root.display()))?;
    let normal = plain(&root)?;
    if !Path::new(&normal).is_absolute() || fs::canonicalize(&normal).ok().as_ref() != Some(&root) {
        return Err("the program folder has no ordinary Windows PATH spelling".into());
    }
    let entry = format!(r"{}\bin", normal.trim_end_matches('\\'));
    if entry.contains([';', '"', '%']) {
        return Err(
            "the command directory contains a character that cannot be added safely to PATH".into(),
        );
    }
    Ok(entry)
}

/// Split on delimiters outside quotes, retaining every entry byte-for-byte, including empties.
fn parts(text: &str) -> Result<Vec<&str>, String> {
    let mut quoted = false;
    let parts = text
        .split(|c| match c {
            '"' => {
                quoted = !quoted;
                false
            }
            ';' => !quoted,
            _ => false,
        })
        .collect();
    if quoted {
        return Err(r"HKCU\Environment\Path has unbalanced quotes; left unchanged".into());
    }
    Ok(parts)
}

fn contains(value: &PathValue, entry: &str, command: &Path) -> Result<bool, String> {
    if parts(&value.text)?.contains(&entry) {
        return Ok(true);
    }
    let expanded;
    let search = if value.expandable && value.text.contains('%') {
        expanded = winsafe::ExpandEnvironmentStrings(&value.text).map_err(key_error)?;
        expanded.as_str()
    } else {
        &value.text
    };
    Ok(parts(search)?.into_iter().any(|part| {
        let spelling = Path::new(part.trim_matches('"'));
        spelling.is_absolute() && fs::canonicalize(spelling).ok().as_deref() == Some(command)
    }))
}

fn appended(before: Option<&PathValue>, entry: &str) -> Result<PathValue, String> {
    let mut after = before.cloned().unwrap_or(PathValue {
        text: String::new(),
        expandable: false,
    });
    if !after.text.is_empty() {
        after.text.push(';');
    }
    after.text.push_str(entry);
    if after.text.encode_utf16().count() >= PATH_LIMIT {
        return Err(
            r"HKCU\Environment\Path would exceed Windows' environment variable limit; left unchanged"
                .into(),
        );
    }
    Ok(after)
}

fn read_receipt(layout: &Layout) -> Result<Option<Receipt>, String> {
    let path = layout.root.join(RECEIPT);
    read_private(&path, RECEIPT_MAX)
        .map_err(|e| e.to_string())?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())))
        .transpose()
}

fn save_receipt(layout: &Layout, record: &Receipt) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    write_atomic(&layout.root.join(RECEIPT), &bytes).map_err(|e| e.to_string())
}

fn forget_receipt(layout: &Layout) -> Result<(), String> {
    fs::remove_file(layout.root.join(RECEIPT)).map_err(|e| e.to_string())
}

impl Receipt {
    fn check_entry(&self, entry: &str) -> Result<(), String> {
        if self.entry == entry {
            Ok(())
        } else {
            Err("the user PATH receipt names a different command directory".into())
        }
    }

    fn owns_entry(&self, current: Option<&PathValue>) -> Result<bool, String> {
        let State::Pending(before) = &self.state else {
            return Ok(true);
        };
        if current == before.as_ref() {
            return Ok(false);
        }
        if current == Some(&appended(before.as_ref(), &self.entry)?) {
            return Ok(true);
        }
        Err(
            r"HKCU\Environment\Path changed during an interrupted Cataly registration; left unchanged"
                .into(),
        )
    }
}

/// Register the activated native command directory under the installation lock.
pub(crate) fn register_user_path(layout: &Layout) -> Result<(), String> {
    register_at(layout, ENVIRONMENT)
}

fn register_at(layout: &Layout, key_name: &str) -> Result<(), String> {
    let entry = command_entry(layout)?;
    let command = fs::canonicalize(&entry).map_err(|e| format!("{entry}: {e}"))?;
    let mut receipt = read_receipt(layout)?;
    if let Some(record) = &receipt {
        record.check_entry(&entry)?;
    }
    // The registry transaction prevents a concurrent editor (including another prefix's installer)
    // from being overwritten by a stale read/modify/write of the shared Path value.
    let transaction = HTRANSACTION::CreateTransaction(None, None, None, "Register Cataly PATH")
        .map_err(key_error)?;
    let (key, _) = HKEY::CURRENT_USER
        .RegCreateKeyTransacted(
            key_name,
            None,
            co::REG_OPTION::NON_VOLATILE,
            co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
            None,
            &transaction,
        )
        .map_err(key_error)?;
    let before = value(&key)?;
    if let Some(previous) = &mut receipt
        && previous.owns_entry(before.as_ref())?
        && let Some(value) = &before
        && parts(&value.text)?.contains(&entry.as_str())
    {
        if matches!(previous.state, State::Pending(_)) {
            previous.state = State::Added;
            save_receipt(layout, previous)?;
        }
        return Ok(());
    }
    if let Some(value) = &before
        && contains(value, &entry, &command)?
    {
        // There is an existing spelling, but it is not ours to remove.
        return if receipt.is_some() {
            forget_receipt(layout)
        } else {
            Ok(())
        };
    }
    let after = appended(before.as_ref(), &entry)?;
    let mut receipt = Receipt {
        entry,
        created_value: before.is_none(),
        state: State::Pending(before),
    };
    save_receipt(layout, &receipt)?;
    if let Err(error) =
        write_value(&key, after).and_then(|()| transaction.CommitTransaction().map_err(key_error))
    {
        forget_receipt(layout).map_err(|cleanup| format!("{error}; {cleanup}"))?;
        return Err(error);
    }
    receipt.state = State::Added;
    save_receipt(layout, &receipt)
}

pub(super) fn remove_user_path(layout: &Layout) -> Result<(), String> {
    remove_at(layout, ENVIRONMENT)
}

fn remove_at(layout: &Layout, key_name: &str) -> Result<(), String> {
    let Some(receipt) = read_receipt(layout)? else {
        return Ok(()); // An opt-out or a preexisting entry never authorizes a registry edit.
    };
    let entry = command_entry(layout)?;
    receipt.check_entry(&entry)?;
    let transaction = HTRANSACTION::CreateTransaction(None, None, None, "Remove Cataly PATH")
        .map_err(key_error)?;
    let key = match HKEY::CURRENT_USER.RegOpenKeyTransacted(
        key_name,
        co::REG_OPTION::default(),
        co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
        &transaction,
    ) {
        Ok(key) => key,
        Err(co::ERROR::FILE_NOT_FOUND) => return forget_receipt(layout),
        Err(e) => return Err(key_error(e)),
    };
    let before = value(&key)?;
    if receipt.owns_entry(before.as_ref())?
        && let Some(mut value) = before
    {
        let mut parts = parts(&value.text)?;
        let mut found = parts.iter().enumerate().filter(|(_, part)| **part == entry);
        if let Some((index, _)) = found.next() {
            if found.next().is_some() {
                return Err(
                    r"HKCU\Environment\Path contains more than one exact Cataly entry; left unchanged"
                        .into(),
                );
            }
            parts.remove(index);
            if parts.is_empty() && receipt.created_value && !value.expandable {
                key.RegDeleteValue(Some(PATH)).map_err(key_error)?;
            } else {
                value.text = parts.join(";");
                write_value(&key, value)?;
            }
            transaction.CommitTransaction().map_err(key_error)?;
        }
    }
    forget_receipt(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::ensure_private_dir;
    use crate::sys::fs::tests::{Scratch, scratch};

    /// The fixture never opens HKCU\Environment, even if a test panics.
    struct Fixture {
        _scratch: Scratch,
        name: String,
        layout: Layout,
        entry: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = scratch("windows-path");
            let root = dir.join("program space");
            ensure_private_dir(&root.join("bin")).unwrap();
            let layout = Layout {
                command: root.join("bin/cataly.exe"),
                root,
                extension: dir.join("omp/cataly.ts"),
                package: None,
            };
            let entry = command_entry(&layout).unwrap();
            Self {
                _scratch: dir,
                name: format!(
                    r"Software\Cataly-test-path-{}-{}",
                    std::process::id(),
                    crate::sys::unique_stem()
                ),
                layout,
                entry,
            }
        }

        fn with_key<T>(&self, f: impl FnOnce(&HKEY) -> T) -> T {
            let (key, _) = HKEY::CURRENT_USER
                .RegCreateKeyEx(
                    &self.name,
                    None,
                    co::REG_OPTION::NON_VOLATILE,
                    co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
                    None,
                )
                .unwrap();
            f(&key)
        }

        fn set(&self, data: RegistryValue) {
            self.with_key(|key| key.RegSetValueEx(Some(PATH), data).unwrap());
        }

        fn read(&self) -> Option<PathValue> {
            self.with_key(|key| value(key).unwrap())
        }

        fn register(&self) -> Result<(), String> {
            register_at(&self.layout, &self.name)
        }

        fn remove(&self) -> Result<(), String> {
            remove_at(&self.layout, &self.name)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = HKEY::CURRENT_USER.RegDeleteKey(&self.name);
        }
    }

    #[test]
    fn registration_keeps_both_string_kinds_and_owner_edits() {
        for expandable in [false, true] {
            let fixture = Fixture::new();
            let raw = format!(
                r#";"C:\Owner;Tools";;%SystemRoot%\Tools;{}\bin;"#,
                "x".repeat(1100)
            );
            fixture.with_key(|key| {
                key.RegSetValueEx(Some("Other"), RegistryValue::Dword(42))
                    .unwrap();
                write_value(
                    key,
                    PathValue {
                        text: raw.clone(),
                        expandable,
                    },
                )
                .unwrap();
            });
            fixture.register().unwrap();
            fixture.register().unwrap();
            assert_eq!(
                fixture.read(),
                Some(PathValue {
                    text: format!("{raw};{}", fixture.entry),
                    expandable,
                })
            );

            let added_by_user = r";C:\Owner’s Tools;";
            fixture.with_key(|key| {
                write_value(
                    key,
                    PathValue {
                        text: format!("{raw};{}{added_by_user}", fixture.entry),
                        expandable,
                    },
                )
                .unwrap();
            });
            fixture.remove().unwrap();
            fixture.remove().unwrap();
            assert_eq!(
                fixture.read(),
                Some(PathValue {
                    text: format!("{raw}{added_by_user}"),
                    expandable,
                })
            );
            fixture.with_key(|key| {
                assert!(matches!(
                    key.RegQueryValueEx(Some("Other")),
                    Ok(RegistryValue::Dword(42))
                ));
            });
        }
    }

    #[test]
    fn preexisting_case_and_directory_aliases_do_not_become_owned() {
        let fixture = Fixture::new();
        let parent = fixture.entry.strip_suffix("bin").unwrap();
        let raw = format!(r#""{parent}BIN\.";{};{}"#, fixture.entry, fixture.entry);
        fixture.set(RegistryValue::Sz(format!(r#""{parent}BIN\.""#)));
        fixture.register().unwrap();
        assert_eq!(fixture.read().unwrap().text, format!(r#""{parent}BIN\.""#));

        fixture.set(RegistryValue::Sz(raw.clone()));
        fixture.register().unwrap();
        fixture.remove().unwrap();
        assert_eq!(fixture.read().unwrap().text, raw);
    }

    #[test]
    fn uninstall_distinguishes_an_absent_value_from_an_empty_one() {
        let fixture = Fixture::new();
        fixture.register().unwrap();
        assert_eq!(fixture.read().unwrap().text, fixture.entry);
        fixture.remove().unwrap();
        assert!(fixture.read().is_none());

        for expandable in [false, true] {
            let empty = PathValue {
                text: String::new(),
                expandable,
            };
            fixture.with_key(|key| write_value(key, empty.clone()).unwrap());
            fixture.register().unwrap();
            fixture.remove().unwrap();
            assert_eq!(fixture.read(), Some(empty));
        }
    }

    #[test]
    fn registration_and_uninstall_refuse_replaced_or_ambiguous_values() {
        let fixture = Fixture::new();
        fixture.set(RegistryValue::Dword(7));
        assert!(fixture.register().unwrap_err().contains("REG_SZ"));
        fixture.with_key(|key| {
            assert!(matches!(
                key.RegQueryValueEx(Some(PATH)),
                Ok(RegistryValue::Dword(7))
            ));
        });

        fixture.set(RegistryValue::Sz(r"C:\Tools".into()));
        fixture.register().unwrap();
        fixture.set(RegistryValue::Dword(11));
        assert!(fixture.remove().unwrap_err().contains("REG_SZ"));
        fixture.with_key(|key| {
            assert!(matches!(
                key.RegQueryValueEx(Some(PATH)),
                Ok(RegistryValue::Dword(11))
            ));
        });

        let duplicate = format!("{};{}", fixture.entry, fixture.entry);
        fixture.set(RegistryValue::Sz(duplicate.clone()));
        assert!(fixture.remove().unwrap_err().contains("more than one"));
        assert_eq!(fixture.read().unwrap().text, duplicate);
    }

    #[test]
    fn interrupted_registration_does_not_claim_an_unexplained_path_edit() {
        let fixture = Fixture::new();
        let before = PathValue {
            text: r"C:\Tools".into(),
            expandable: false,
        };
        save_receipt(
            &fixture.layout,
            &Receipt {
                entry: fixture.entry.clone(),
                created_value: false,
                state: State::Pending(Some(before.clone())),
            },
        )
        .unwrap();

        let external = format!(r"C:\Other;{}", fixture.entry);
        fixture.set(RegistryValue::Sz(external.clone()));
        assert!(fixture.remove().unwrap_err().contains("interrupted"));
        assert_eq!(fixture.read().unwrap().text, external);

        fixture.set(RegistryValue::Sz(format!(
            "{};{}",
            before.text, fixture.entry
        )));
        fixture.remove().unwrap();
        assert_eq!(fixture.read(), Some(before));
    }
}
