//! Where keys stand: the system's keychain. A key goes there and comes back
//! over a pipe, so no process list shows it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

const SERVICE: &str = "Spiral connectors";

/// What a service gave: the key, and what brings the next one.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<String>,
}

/// A key never shows itself.
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(hidden)")
    }
}

pub trait Vault: Send + Sync {
    fn get(&self, name: &str) -> Result<Option<Key>, String>;
    fn set(&self, name: &str, key: &Key) -> Result<(), String>;
    fn remove(&self, name: &str) -> Result<(), String>;
}

/// The keychain of macOS, and the secret service elsewhere.
#[derive(Debug, Clone, Copy, Default)]
pub struct Keychain;

fn run(program: &str, args: &[&str], stdin: &str) -> Result<(i32, String), String> {
    let failed = |error: std::io::Error| format!("The keychain did not answer: {error}");
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(stdin.as_bytes()).map_err(failed)?;
    }
    let out = child.wait_with_output().map_err(failed)?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((out.status.code().unwrap_or(-1), text))
}

/// A key as letters that no shell and no keychain tool reads as anything
/// else.
fn packed(key: &Key) -> Result<String, String> {
    let text = serde_json::to_string(key).map_err(|error| error.to_string())?;
    Ok(text.bytes().map(|byte| format!("{byte:02x}")).collect())
}

fn unpacked(text: &str) -> Option<Key> {
    let bytes: Option<Vec<u8>> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect();
    serde_json::from_slice(&bytes?).ok()
}

const MAC: bool = cfg!(target_os = "macos");

impl Vault for Keychain {
    fn get(&self, name: &str) -> Result<Option<Key>, String> {
        let (code, text) = match MAC {
            true => run(
                "security",
                &["find-generic-password", "-s", SERVICE, "-a", name, "-w"],
                "",
            )?,
            false => run(
                "secret-tool",
                &["lookup", "service", SERVICE, "account", name],
                "",
            )?,
        };
        match code {
            0 if !text.is_empty() => unpacked(&text)
                .map(Some)
                .ok_or("The keychain holds something else under this name.".into()),
            // Nothing there: 44 says so on macOS, 1 or nothing elsewhere.
            0 | 1 | 44 => Ok(None),
            _ => Err("The keychain is locked or refused.".into()),
        }
    }

    fn set(&self, name: &str, key: &Key) -> Result<(), String> {
        let packed = packed(key)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err("This is no name for a key.".into());
        }
        // The macOS tool reads no longer line, and would keep a part of it.
        if packed.len() > 3900 {
            return Err("The key is too long for the keychain.".into());
        }
        let code = match MAC {
            true => {
                let line = format!(
                    "add-generic-password -U -s \"{SERVICE}\" -a \"{name}\" -w \"{packed}\"\n"
                );
                run("security", &["-i"], &line)?.0
            }
            false => {
                let args = [
                    "store", "--label", SERVICE, "service", SERVICE, "account", name,
                ];
                run("secret-tool", &args, &packed)?.0
            }
        };
        // The tool may say all is well and have kept nothing.
        match code == 0 && self.get(name)?.as_ref() == Some(key) {
            true => Ok(()),
            false => Err("The keychain did not keep the key.".into()),
        }
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        let (code, _) = match MAC {
            true => run(
                "security",
                &["delete-generic-password", "-s", SERVICE, "-a", name],
                "",
            )?,
            false => run(
                "secret-tool",
                &["clear", "service", SERVICE, "account", name],
                "",
            )?,
        };
        match code {
            0 | 1 | 44 => Ok(()),
            _ => Err("The keychain is locked or refused.".into()),
        }
    }
}

/// Keys that end with the program, for tests.
#[derive(Default)]
pub struct Memory(Mutex<BTreeMap<String, Key>>);

impl Vault for Memory {
    fn get(&self, name: &str) -> Result<Option<Key>, String> {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(all.get(name).cloned())
    }

    fn set(&self, name: &str, key: &Key) -> Result<(), String> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.insert(name.into(), key.clone());
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.remove(name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_packs_and_never_shows_itself() -> Result<(), String> {
        let key = Key {
            key: "a\"b\\c é".into(),
            refresh: Some("next".into()),
        };
        let packed = packed(&key)?;
        assert!(packed.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(unpacked(&packed), Some(key.clone()));
        assert_eq!(unpacked("zz"), None);
        assert_eq!(unpacked("7"), None);
        assert_eq!(format!("{key:?}"), "Key(hidden)");
        Ok(())
    }

    /// Run by hand: it writes to the person's own keychain and cleans up.
    #[test]
    #[ignore = "uses the keychain of this machine"]
    fn the_keychain_keeps_a_long_key() -> Result<(), String> {
        let name = "spiral-test-of-the-keychain";
        for length in [40, 600, 1900] {
            let key = Key {
                key: "x".repeat(length),
                refresh: Some("é".into()),
            };
            let kept = Keychain.set(name, &key);
            Keychain.remove(name)?;
            assert_eq!(kept, Ok(()), "{length} letters");
            assert_eq!(Keychain.get(name)?, None);
        }
        let long = Key {
            key: "x".repeat(4000),
            refresh: None,
        };
        assert!(Keychain.set(name, &long).is_err());
        Ok(())
    }
}
