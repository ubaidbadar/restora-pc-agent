//! Best-effort Edge provisioning for interactive portable launches only.
use std::{fs, io, path::Path};
use winreg::{
    RegKey, RegValue,
    enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ},
};

const EDGE_KEY: &str = r"Software\Policies\Microsoft\Edge";
const EDGE_VALUE: &str = "WebAppInstallForceList";
const OUR_POLICY: &str = r#"[{"url":"https://app.restora.live","default_launch_container":"window","create_desktop_shortcut":true,"fallback_app_name":"Restora"}]"#;
const OFF: &str = "pwa-install.off";
const OWNED: &str = "pwa-policy-owned-v1";

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn get_policy(root: &RegKey, path: &str) -> io::Result<Option<RegValue>> {
    match optional(root.open_subkey_with_flags(path, KEY_QUERY_VALUE))? {
        Some(key) => optional(key.get_raw_value(EDGE_VALUE)),
        None => Ok(None),
    }
}

fn ours(value: &RegValue) -> bool {
    value.vtype == REG_SZ
        && value.bytes
            == OUR_POLICY
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
}

/// Operate only on an empty policy slot. Editing an admin's entire JSON value
/// could lose concurrent policy updates or remove an app the admin deployed.
fn install(root: &RegKey, path: &str, folder: &Path) -> io::Result<bool> {
    if get_policy(root, path)?.is_some() {
        return Ok(false);
    }
    let (key, _) = root.create_subkey_with_flags(path, KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    if optional(key.get_raw_value(EDGE_VALUE))?.is_some() {
        return Ok(false);
    }
    key.set_value(EDGE_VALUE, &OUR_POLICY)?;
    // If tracking fails, leave the policy alone rather than assuming ownership
    // later. An administrator can still remove it through normal Windows tools.
    fs::write(folder.join(OWNED), b"restora-managed-policy-v1")?;
    Ok(true)
}

fn uninstall(root: &RegKey, path: &str, folder: &Path) -> io::Result<bool> {
    let owner = folder.join(OWNED);
    if optional(fs::read(&owner))?.as_deref() != Some(b"restora-managed-policy-v1") {
        return Ok(false);
    }
    let mut removed = false;
    if let Some(key) = optional(root.open_subkey_with_flags(path, KEY_QUERY_VALUE | KEY_SET_VALUE))?
        && optional(key.get_raw_value(EDGE_VALUE))?
            .as_ref()
            .is_some_and(ours)
    {
        key.delete_value(EDGE_VALUE)?;
        removed = true;
    }
    optional(fs::remove_file(owner))?;
    Ok(removed)
}

fn apply(request: Option<bool>) -> io::Result<()> {
    let folder = crate::config::folder();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("pwa-policy.lock"))?;
    // Serialize Restora's own maintenance actions and normal launches.
    lock.lock()?;
    let user = RegKey::predef(HKEY_CURRENT_USER);
    match request {
        Some(false) => {
            fs::write(folder.join(OFF), b"")?;
            if uninstall(&user, EDGE_KEY, &folder)? {
                tracing::info!("Removed Restora's managed Edge PWA policy");
            }
        }
        Some(true) | None => {
            if request == Some(true) {
                optional(fs::remove_file(folder.join(OFF)))?;
            } else if folder.join(OFF).try_exists()? {
                return Ok(());
            }
            if get_policy(&RegKey::predef(HKEY_LOCAL_MACHINE), EDGE_KEY)?.is_none()
                && install(&user, EDGE_KEY, &folder)?
            {
                tracing::info!("Registered Restora in the current user's managed Edge PWA policy");
            }
        }
    }
    Ok(())
}

pub fn ensure_installed() -> io::Result<()> {
    apply(None)
}

pub fn configure(install: bool) -> io::Result<()> {
    apply(Some(install))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_policy_is_removable_but_admin_policy_is_not() -> io::Result<()> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("restora-managed-pwa-{nonce}"));
        let path = format!(r"Software\RestoraManagedPwaTest-{nonce}");
        let root = RegKey::predef(HKEY_CURRENT_USER);
        fs::create_dir(&folder)?;
        let result = (|| {
            let (key, _) = root.create_subkey(&path)?;
            key.set_value(EDGE_VALUE, &OUR_POLICY)?;
            assert!(!install(&root, &path, &folder)?);
            assert!(!uninstall(&root, &path, &folder)?);
            assert_eq!(key.get_value::<String, _>(EDGE_VALUE)?, OUR_POLICY);
            let invalid = "malformed admin config";
            key.set_value(EDGE_VALUE, &invalid)?;
            assert!(!install(&root, &path, &folder)?);
            assert_eq!(key.get_value::<String, _>(EDGE_VALUE)?, invalid);
            key.delete_value(EDGE_VALUE)?;
            assert!(install(&root, &path, &folder)?);
            assert!(!install(&root, &path, &folder)?);
            assert_eq!(key.get_value::<String, _>(EDGE_VALUE)?, OUR_POLICY);
            assert!(uninstall(&root, &path, &folder)?);
            assert!(get_policy(&root, &path)?.is_none());
            assert!(install(&root, &path, &folder)?);
            key.set_value(EDGE_VALUE, &invalid)?;
            assert!(!uninstall(&root, &path, &folder)?);
            assert_eq!(key.get_value::<String, _>(EDGE_VALUE)?, invalid);
            Ok(())
        })();
        let _ = root.delete_subkey_all(&path);
        let _ = fs::remove_dir_all(folder);
        result
    }
}
