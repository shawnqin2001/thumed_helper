use crate::error::{Invalid, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_yaml_ng::{Mapping, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

const MAX_ZIP_ENTRIES: usize = 64;
const MAX_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_BACKUP_ATTEMPTS: u32 = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportOutcome {
    pub kubeconfig: PathBuf,
    pub backup: Option<PathBuf>,
}

/// Normalize a user-supplied path from manual typing or terminal drag-and-drop.
///
/// Strips surrounding matching quotes, unescapes backslash-escaped characters
/// on Unix (only when unquoted, never on Windows where `\` is a separator),
/// and expands a leading `~`.
pub fn normalize_user_path(raw: &str, home: Option<&Path>) -> PathBuf {
    normalize_user_path_for(raw, home, cfg!(unix))
}

fn normalize_user_path_for(raw: &str, home: Option<&Path>, unix_unescape: bool) -> PathBuf {
    let trimmed = raw.trim();
    let (unquoted, was_quoted) = strip_matching_quotes(trimmed);
    let cleaned = if !was_quoted && unix_unescape {
        unescape_unix_path(unquoted)
    } else {
        unquoted.to_string()
    };
    expand_tilde(&cleaned, home)
}

fn strip_matching_quotes(s: &str) -> (&str, bool) {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        (&s[1..s.len() - 1], true)
    } else {
        (s, false)
    }
}

fn unescape_unix_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn expand_tilde(path: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Import a certificate-based kubeconfig ZIP bundle into `destination`.
///
/// Referenced CA, client certificate, and client key files are resolved in
/// memory and embedded as standard `*-data` fields so the target kubeconfig is
/// replaced as a single self-contained file. If `destination` already exists,
/// it is backed up before replacement without modifying any existing cert files.
pub fn import_zip(zip_path: &Path, destination: &Path) -> Result<ImportOutcome> {
    let entries = read_zip_entries(zip_path)?;
    let flattened = build_flattened_kubeconfig(&entries)?;
    install_kubeconfig_bytes(destination, flattened.as_bytes())
}

fn read_zip_entries(zip_path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let meta = match fs::metadata(zip_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Invalid::ConfigSourceNotFound.into());
        }
        Err(error) => return Err(error.into()),
    };
    if !meta.is_file() || meta.len() > MAX_ARCHIVE_BYTES {
        return Err(Invalid::ConfigArchive.into());
    }

    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file).map_err(|_| Invalid::ConfigArchive)?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(Invalid::ConfigArchive.into());
    }

    let mut entries = BTreeMap::new();
    let mut total_bytes: usize = 0;

    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| Invalid::ConfigArchive)?;
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() {
            return Err(Invalid::UnsafeBundlePath.into());
        }
        if let Some(mode) = entry.unix_mode() {
            // POSIX S_IFMT (0o170000) == S_IFLNK (0o120000)
            if (mode & 0o170000) == 0o120000 {
                return Err(Invalid::UnsafeBundlePath.into());
            }
        }

        let Some(norm_name) = normalize_archive_entry_name(entry.name())? else {
            continue;
        };
        if entries.contains_key(&norm_name) {
            return Err(Invalid::ConfigArchive.into());
        }

        // Enforce decompressed byte limits on actual read bytes rather than
        // trusting ZIP header metadata.
        let mut buf = Vec::new();
        entry
            .take((MAX_ENTRY_BYTES as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|_| Invalid::ConfigArchive)?;
        if buf.len() > MAX_ENTRY_BYTES {
            return Err(Invalid::ConfigArchive.into());
        }
        total_bytes = total_bytes
            .checked_add(buf.len())
            .ok_or(Invalid::ConfigArchive)?;
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(Invalid::ConfigArchive.into());
        }

        entries.insert(norm_name, buf);
    }

    Ok(entries)
}

/// Normalize a ZIP entry path to forward-slash relative form.
/// Returns `Ok(None)` for harmless macOS Finder metadata entries to ignore.
fn normalize_archive_entry_name(raw: &str) -> Result<Option<String>> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(Invalid::UnsafeBundlePath.into());
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(Invalid::UnsafeBundlePath.into());
    }

    let mut parts = Vec::new();
    for (idx, part) in normalized.split('/').enumerate() {
        if part.is_empty() || part == "." || part == ".." {
            return Err(Invalid::UnsafeBundlePath.into());
        }
        if idx == 0 && part.contains(':') {
            return Err(Invalid::UnsafeBundlePath.into());
        }
        parts.push(part);
    }

    if is_macos_metadata(&parts) {
        return Ok(None);
    }

    Ok(Some(parts.join("/")))
}

fn is_macos_metadata(parts: &[&str]) -> bool {
    parts.iter().any(|&p| p == "__MACOSX" || p == ".DS_Store")
        || parts
            .last()
            .is_some_and(|last| last.starts_with("._") && last.len() > 2)
}

fn build_flattened_kubeconfig(entries: &BTreeMap<String, Vec<u8>>) -> Result<String> {
    let config_candidates: Vec<(&String, &Vec<u8>)> = entries
        .iter()
        .filter(|(path, _)| path.rsplit('/').next() == Some("config"))
        .collect();
    if config_candidates.len() != 1 {
        return Err(Invalid::ConfigArchive.into());
    }
    let (config_entry_path, config_bytes) = config_candidates[0];
    let config_text = std::str::from_utf8(config_bytes).map_err(|_| Invalid::ConfigArchive)?;

    let mut doc: Value =
        serde_yaml_ng::from_str(config_text).map_err(|_| Invalid::ConfigArchive)?;
    let root = doc.as_mapping_mut().ok_or(Invalid::ConfigArchive)?;

    if mapping_str(root, "apiVersion") != Some("v1") || mapping_str(root, "kind") != Some("Config")
    {
        return Err(Invalid::ConfigArchive.into());
    }

    let current_context = mapping_str(root, "current-context")
        .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
        .ok_or(Invalid::ConfigArchive)?
        .to_string();

    let (active_cluster, active_user) = validate_contexts(root, &current_context)?;
    let cluster_names = flatten_clusters(root, config_entry_path, entries)?;
    let user_names = flatten_users(root, config_entry_path, entries)?;

    if !cluster_names.contains(&active_cluster) || !user_names.contains(&active_user) {
        return Err(Invalid::ConfigArchive.into());
    }

    serde_yaml_ng::to_string(&doc).map_err(|_| Invalid::ConfigArchive.into())
}

fn validate_contexts(root: &Mapping, current_context: &str) -> Result<(String, String)> {
    let contexts = mapping_seq(root, "contexts").ok_or(Invalid::ConfigArchive)?;
    if contexts.is_empty() {
        return Err(Invalid::ConfigArchive.into());
    }

    let mut matched: Option<(String, String)> = None;
    for item in contexts {
        let entry = item.as_mapping().ok_or(Invalid::ConfigArchive)?;
        let name = mapping_str(entry, "name")
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .ok_or(Invalid::ConfigArchive)?;
        let ctx = mapping_map(entry, "context").ok_or(Invalid::ConfigArchive)?;
        let cluster = mapping_str(ctx, "cluster")
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .ok_or(Invalid::ConfigArchive)?;
        let user = mapping_str(ctx, "user")
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .ok_or(Invalid::ConfigArchive)?;
        if name == current_context {
            if matched.is_some() {
                return Err(Invalid::ConfigArchive.into());
            }
            matched = Some((cluster.to_string(), user.to_string()));
        }
    }

    matched.ok_or_else(|| Invalid::ConfigArchive.into())
}

fn flatten_clusters(
    root: &mut Mapping,
    config_entry_path: &str,
    entries: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeSet<String>> {
    let clusters = mapping_seq_mut(root, "clusters").ok_or(Invalid::ConfigArchive)?;
    if clusters.is_empty() {
        return Err(Invalid::ConfigArchive.into());
    }

    const ALLOWED_CLUSTER_KEYS: [&str; 8] = [
        "server",
        "certificate-authority",
        "certificate-authority-data",
        "tls-server-name",
        "insecure-skip-tls-verify",
        "disable-compression",
        "proxy-url",
        "extensions",
    ];

    let mut names = BTreeSet::new();
    for item in clusters {
        let entry = item.as_mapping_mut().ok_or(Invalid::ConfigArchive)?;
        let name = mapping_str(entry, "name")
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .ok_or(Invalid::ConfigArchive)?
            .to_string();
        if !names.insert(name) {
            return Err(Invalid::ConfigArchive.into());
        }

        let cluster = mapping_map_mut(entry, "cluster").ok_or(Invalid::ConfigArchive)?;
        for key in cluster.keys() {
            let Some(key_str) = key.as_str() else {
                return Err(Invalid::ConfigArchive.into());
            };
            if !ALLOWED_CLUSTER_KEYS.contains(&key_str) {
                return Err(Invalid::ConfigArchive.into());
            }
        }
        let server = mapping_str(cluster, "server")
            .filter(|s| {
                !s.chars().any(char::is_control)
                    && (s.starts_with("https://") || s.starts_with("http://"))
            })
            .ok_or(Invalid::ConfigArchive)?;
        if server.len() <= "http://".len() {
            return Err(Invalid::ConfigArchive.into());
        }

        inline_optional_file_field(
            cluster,
            "certificate-authority",
            "certificate-authority-data",
            config_entry_path,
            entries,
            false,
        )?;
    }

    Ok(names)
}

fn flatten_users(
    root: &mut Mapping,
    config_entry_path: &str,
    entries: &BTreeMap<String, Vec<u8>>,
) -> Result<BTreeSet<String>> {
    let users = mapping_seq_mut(root, "users").ok_or(Invalid::ConfigArchive)?;
    if users.is_empty() {
        return Err(Invalid::ConfigArchive.into());
    }

    const ALLOWED_USER_KEYS: [&str; 4] = [
        "client-certificate",
        "client-certificate-data",
        "client-key",
        "client-key-data",
    ];

    let mut names = BTreeSet::new();
    for item in users {
        let entry = item.as_mapping_mut().ok_or(Invalid::ConfigArchive)?;
        let name = mapping_str(entry, "name")
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .ok_or(Invalid::ConfigArchive)?
            .to_string();
        if !names.insert(name) {
            return Err(Invalid::ConfigArchive.into());
        }

        let user = mapping_map_mut(entry, "user").ok_or(Invalid::ConfigArchive)?;
        for key in user.keys() {
            let Some(key_str) = key.as_str() else {
                return Err(Invalid::ConfigArchive.into());
            };
            if !ALLOWED_USER_KEYS.contains(&key_str) {
                return Err(Invalid::ConfigArchive.into());
            }
        }

        inline_optional_file_field(
            user,
            "client-certificate",
            "client-certificate-data",
            config_entry_path,
            entries,
            true,
        )?;
        inline_optional_file_field(
            user,
            "client-key",
            "client-key-data",
            config_entry_path,
            entries,
            true,
        )?;
    }

    Ok(names)
}

fn inline_optional_file_field(
    map: &mut Mapping,
    file_key: &str,
    data_key: &str,
    config_entry_path: &str,
    entries: &BTreeMap<String, Vec<u8>>,
    required: bool,
) -> Result<()> {
    let file_yaml_key = Value::String(file_key.to_string());
    let data_yaml_key = Value::String(data_key.to_string());

    let has_file = map.contains_key(&file_yaml_key);
    let has_data = map.contains_key(&data_yaml_key);

    if has_file && has_data {
        return Err(Invalid::ConfigArchive.into());
    }
    if !has_file && !has_data {
        if required {
            return Err(Invalid::ConfigArchive.into());
        }
        return Ok(());
    }

    if has_data {
        let encoded = mapping_str(map, data_key)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(Invalid::ConfigArchive)?;
        let decoded = BASE64_STANDARD
            .decode(encoded)
            .map_err(|_| Invalid::ConfigArchive)?;
        if decoded.is_empty() {
            return Err(Invalid::ConfigArchive.into());
        }
        return Ok(());
    }

    let raw_ref = mapping_str(map, file_key)
        .ok_or(Invalid::ConfigArchive)?
        .to_string();
    let bytes = resolve_bundle_file(config_entry_path, &raw_ref, entries)?;
    let encoded = BASE64_STANDARD.encode(bytes);
    map.remove(&file_yaml_key);
    map.insert(data_yaml_key, Value::String(encoded));
    Ok(())
}

fn resolve_bundle_file<'a>(
    config_entry_path: &str,
    raw_ref: &str,
    entries: &'a BTreeMap<String, Vec<u8>>,
) -> Result<&'a [u8]> {
    let rel = normalize_relative_reference(raw_ref)?;

    let mut candidates = BTreeSet::new();
    candidates.insert(rel.clone());

    if let Some(config_dir) = parent_segment(config_entry_path) {
        candidates.insert(format!("{}/{}", config_dir, rel));
        if let Some(config_parent_dir) = parent_segment(config_dir) {
            candidates.insert(format!("{}/{}", config_parent_dir, rel));
        }
    }

    let matches: Vec<&[u8]> = candidates
        .iter()
        .filter_map(|candidate| entries.get(candidate).map(Vec::as_slice))
        .collect();

    match matches.len() {
        0 => Err(Invalid::MissingBundleCert.into()),
        1 => {
            if matches[0].is_empty() {
                return Err(Invalid::MissingBundleCert.into());
            }
            Ok(matches[0])
        }
        _ => Err(Invalid::ConfigArchive.into()),
    }
}

fn normalize_relative_reference(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(Invalid::UnsafeBundlePath.into());
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(Invalid::UnsafeBundlePath.into());
    }
    let mut parts = Vec::new();
    for (idx, part) in normalized.split('/').enumerate() {
        if part.is_empty() || part == "." || part == ".." {
            return Err(Invalid::UnsafeBundlePath.into());
        }
        if idx == 0 && part.contains(':') {
            return Err(Invalid::UnsafeBundlePath.into());
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

fn parent_segment(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

fn mapping_str<'a>(map: &'a Mapping, key: &str) -> Option<&'a str> {
    map.get(Value::String(key.to_string()))
        .and_then(Value::as_str)
}

fn mapping_seq<'a>(map: &'a Mapping, key: &str) -> Option<&'a Vec<Value>> {
    map.get(Value::String(key.to_string()))
        .and_then(Value::as_sequence)
}

fn mapping_seq_mut<'a>(map: &'a mut Mapping, key: &str) -> Option<&'a mut Vec<Value>> {
    map.get_mut(Value::String(key.to_string()))
        .and_then(Value::as_sequence_mut)
}

fn mapping_map<'a>(map: &'a Mapping, key: &str) -> Option<&'a Mapping> {
    map.get(Value::String(key.to_string()))
        .and_then(Value::as_mapping)
}

fn mapping_map_mut<'a>(map: &'a mut Mapping, key: &str) -> Option<&'a mut Mapping> {
    map.get_mut(Value::String(key.to_string()))
        .and_then(Value::as_mapping_mut)
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn install_kubeconfig_bytes(destination: &Path, new_bytes: &[u8]) -> Result<ImportOutcome> {
    install_kubeconfig_bytes_with(destination, new_bytes, backup_existing_file, |from, to| {
        fs::rename(from, to).map_err(Into::into)
    })
}

fn install_kubeconfig_bytes_with(
    destination: &Path,
    new_bytes: &[u8],
    backup_fn: impl FnOnce(&Path, &Path, &str) -> Result<PathBuf>,
    rename_fn: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<ImportOutcome> {
    let kube_dir = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or(Invalid::UnsafeBundlePath)?;
    let dest_name = destination
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or(Invalid::UnsafeBundlePath)?;

    ensure_safe_kube_dir(kube_dir)?;

    let existing = match fs::symlink_metadata(destination) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(Invalid::UnsafeBundlePath.into());
            }
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp_path = kube_dir.join(format!(
        ".{}.import-{}-{}.tmp",
        dest_name,
        std::process::id(),
        nonce
    ));
    write_private_new_file(&temp_path, new_bytes)?;
    let mut temp_guard = TempFileGuard::new(temp_path.clone());

    let backup = if existing {
        Some(backup_fn(destination, kube_dir, dest_name)?)
    } else {
        None
    };

    if let Err(error) = rename_fn(&temp_path, destination) {
        if let Some(backup_path) = &backup {
            let _ = fs::remove_file(backup_path);
        }
        return Err(error);
    }
    temp_guard.disarm();

    Ok(ImportOutcome {
        kubeconfig: destination.to_path_buf(),
        backup,
    })
}

fn ensure_safe_kube_dir(kube_dir: &Path) -> Result<()> {
    match fs::symlink_metadata(kube_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(Invalid::UnsafeBundlePath.into());
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(kube_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(kube_dir, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn backup_existing_file(destination: &Path, kube_dir: &Path, dest_name: &str) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(destination)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(Invalid::UnsafeBundlePath.into());
    }
    let mut src = File::open(destination)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let fd_meta = src.metadata()?;
        if fd_meta.dev() != meta.dev() || fd_meta.ino() != meta.ino() {
            return Err(Invalid::UnsafeBundlePath.into());
        }
    }
    let mut old_bytes = Vec::new();
    src.read_to_end(&mut old_bytes)?;

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    for attempt in 0..MAX_BACKUP_ATTEMPTS {
        let candidate_name = if attempt == 0 {
            format!("{}.bak.{}", dest_name, secs)
        } else {
            format!("{}.bak.{}-{}", dest_name, secs, attempt)
        };
        let candidate = kube_dir.join(candidate_name);
        match write_private_new_file(&candidate, &old_bytes) {
            Ok(()) => return Ok(candidate),
            Err(crate::error::ThumedError::Io(err))
                if err.kind() == io::ErrorKind::AlreadyExists =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique backup filename",
    )
    .into())
}

fn write_private_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let write_result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ThumedError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn unique_dir(name: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "thumed_kube_import_{}_{}_{}",
            name,
            std::process::id(),
            nanos ^ (id as u128)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn create_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    fn sample_config(user: &str, ca: &str, cert: &str, key: &str) -> String {
        format!(
            r#"apiVersion: v1
clusters:
- cluster:
    certificate-authority: {ca}
    server: https://166.111.153.65:6443
  name: med.thu
contexts:
- context:
    cluster: med.thu
    namespace: lanxlab-{user}
    user: {user}
  name: {user}@med.thu
current-context: {user}@med.thu
kind: Config
preferences: {{}}
users:
- name: {user}
  user:
    client-certificate: {cert}
    client-key: {key}
"#
        )
    }

    fn decode_yaml_field(yaml_text: &str, section: &str, inner: &str, field: &str) -> Vec<u8> {
        let doc: Value = serde_yaml_ng::from_str(yaml_text).unwrap();
        let b64 = doc[section][0][inner][field].as_str().unwrap();
        BASE64_STANDARD.decode(b64).unwrap()
    }

    #[test]
    fn normalize_user_path_handles_quotes_unix_escapes_windows_paths_and_tilde() {
        let home = Path::new("/Users/student");
        assert_eq!(
            normalize_user_path_for("  ~/Downloads/student.zip  ", Some(home), true),
            PathBuf::from("/Users/student/Downloads/student.zip")
        );
        assert_eq!(
            normalize_user_path_for(
                "/Users/student/My\\ Downloads/qin\\ \\(1\\).zip ",
                None,
                true
            ),
            PathBuf::from("/Users/student/My Downloads/qin (1).zip")
        );
        assert_eq!(
            normalize_user_path_for("'/Users/student/My Downloads/qin.zip'", None, true),
            PathBuf::from("/Users/student/My Downloads/qin.zip")
        );
        // On Windows, backslashes are path separators and must never be stripped.
        assert_eq!(
            normalize_user_path_for(r#""C:\Users\student\Downloads\qin.zip""#, None, false),
            PathBuf::from(r"C:\Users\student\Downloads\qin.zip")
        );
        assert_eq!(
            normalize_user_path_for(r"~\Downloads\qin.zip", Some(home), false),
            PathBuf::from("/Users/student").join(r"Downloads\qin.zip")
        );
    }

    #[test]
    fn imports_out_user_zip_layout_into_self_contained_kubeconfig() {
        let dir = unique_dir("out_layout");
        let zip_path = dir.join("student_20260425.zip");
        let cfg = sample_config(
            "student01",
            "student01/ca.crt",
            "student01/student01.crt",
            "student01/student01.key",
        );
        create_zip(
            &zip_path,
            &[
                ("out/student01/ca.crt", b"CA-PEM-DATA"),
                ("out/student01/student01.crt", b"CERT-PEM-DATA"),
                ("out/student01/student01.key", b"KEY-PEM-DATA"),
                ("out/student01/student01.csr", b"CSR-IGNORED"),
                ("out/student01/config", cfg.as_bytes()),
                ("__MACOSX/out/student01/._config", b"mac-junk"),
                ("out/student01/.DS_Store", b"finder-junk"),
            ],
        );

        let kube_dir = dir.join(".kube");
        let dest = kube_dir.join("config");
        let outcome = import_zip(&zip_path, &dest).unwrap();
        assert_eq!(outcome.kubeconfig, dest);
        assert!(outcome.backup.is_none());

        let written = fs::read_to_string(&dest).unwrap();
        assert_eq!(
            decode_yaml_field(
                &written,
                "clusters",
                "cluster",
                "certificate-authority-data"
            ),
            b"CA-PEM-DATA"
        );
        assert_eq!(
            decode_yaml_field(&written, "users", "user", "client-certificate-data"),
            b"CERT-PEM-DATA"
        );
        assert_eq!(
            decode_yaml_field(&written, "users", "user", "client-key-data"),
            b"KEY-PEM-DATA"
        );
        // No stray subdirectory or certificate files are written to ~/.kube.
        assert!(!kube_dir.join("student01").exists());
        assert_eq!(fs::read_dir(&kube_dir).unwrap().count(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&kube_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn supports_root_user_dir_flat_and_inline_zip_layouts() {
        let dir = unique_dir("alt_layouts");

        // Layout A: <user>/config + <user>/ca.crt (no out/ prefix)
        let zip_a = dir.join("a.zip");
        let cfg_a = sample_config("u1", "u1/ca.crt", "u1/u1.crt", "u1/u1.key");
        create_zip(
            &zip_a,
            &[
                ("u1/config", cfg_a.as_bytes()),
                ("u1/ca.crt", b"CA-A"),
                ("u1/u1.crt", b"CERT-A"),
                ("u1/u1.key", b"KEY-A"),
            ],
        );
        let dest_a = dir.join("kube_a/config");
        import_zip(&zip_a, &dest_a).unwrap();
        assert_eq!(
            decode_yaml_field(
                &fs::read_to_string(&dest_a).unwrap(),
                "users",
                "user",
                "client-key-data"
            ),
            b"KEY-A"
        );

        // Layout B: root config + flat certs
        let zip_b = dir.join("b.zip");
        let cfg_b = sample_config("u2", "ca.crt", "u2.crt", "u2.key");
        create_zip(
            &zip_b,
            &[
                ("config", cfg_b.as_bytes()),
                ("ca.crt", b"CA-B"),
                ("u2.crt", b"CERT-B"),
                ("u2.key", b"KEY-B"),
            ],
        );
        let dest_b = dir.join("kube_b/config");
        import_zip(&zip_b, &dest_b).unwrap();
        assert_eq!(
            decode_yaml_field(
                &fs::read_to_string(&dest_b).unwrap(),
                "users",
                "user",
                "client-key-data"
            ),
            b"KEY-B"
        );

        // Layout C: already-inlined *-data kubeconfig
        let zip_c = dir.join("c.zip");
        let inline_cfg = format!(
            r#"apiVersion: v1
kind: Config
current-context: u3@med.thu
clusters:
- name: med.thu
  cluster:
    server: https://166.111.153.65:6443
    certificate-authority-data: {}
contexts:
- name: u3@med.thu
  context:
    cluster: med.thu
    user: u3
users:
- name: u3
  user:
    client-certificate-data: {}
    client-key-data: {}
"#,
            BASE64_STANDARD.encode(b"CA-C"),
            BASE64_STANDARD.encode(b"CERT-C"),
            BASE64_STANDARD.encode(b"KEY-C"),
        );
        create_zip(&zip_c, &[("config", inline_cfg.as_bytes())]);
        let dest_c = dir.join("kube_c/config");
        import_zip(&zip_c, &dest_c).unwrap();
        assert_eq!(
            decode_yaml_field(
                &fs::read_to_string(&dest_c).unwrap(),
                "users",
                "user",
                "client-key-data"
            ),
            b"KEY-C"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn renewal_with_same_relative_key_path_preserves_old_backup_credentials() {
        let dir = unique_dir("renewal");
        let kube_dir = dir.join(".kube");
        let old_cert_dir = kube_dir.join("student01");
        fs::create_dir_all(&old_cert_dir).unwrap();
        fs::write(old_cert_dir.join("ca.crt"), b"OLD-CA").unwrap();
        fs::write(old_cert_dir.join("student01.crt"), b"OLD-CERT").unwrap();
        fs::write(old_cert_dir.join("student01.key"), b"OLD-KEY").unwrap();

        let old_cfg = sample_config(
            "student01",
            "student01/ca.crt",
            "student01/student01.crt",
            "student01/student01.key",
        );
        let dest = kube_dir.join("config");
        fs::write(&dest, &old_cfg).unwrap();

        // Renewal bundle uses the exact same relative key path with DIFFERENT key bytes.
        let new_zip = dir.join("renewal.zip");
        create_zip(
            &new_zip,
            &[
                ("out/student01/ca.crt", b"NEW-CA"),
                ("out/student01/student01.crt", b"NEW-CERT"),
                ("out/student01/student01.key", b"NEW-KEY"),
                ("out/student01/config", old_cfg.as_bytes()),
            ],
        );

        let outcome = import_zip(&new_zip, &dest).unwrap();
        let backup_path = outcome.backup.expect("expected backup of existing config");
        assert!(backup_path.is_file());

        // New active config uses NEW-KEY inline.
        let active_yaml = fs::read_to_string(&dest).unwrap();
        assert_eq!(
            decode_yaml_field(&active_yaml, "users", "user", "client-key-data"),
            b"NEW-KEY"
        );

        // Backup still references student01/student01.key, which STILL contains OLD-KEY!
        let backup_yaml = fs::read_to_string(&backup_path).unwrap();
        assert_eq!(backup_yaml, old_cfg);
        assert_eq!(
            fs::read(old_cert_dir.join("student01.key")).unwrap(),
            b"OLD-KEY"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forced_backup_or_rename_failure_leaves_active_config_and_creds_untouched() {
        let dir = unique_dir("rollback");
        let kube_dir = dir.join(".kube");
        let cert_dir = kube_dir.join("student01");
        fs::create_dir_all(&cert_dir).unwrap();
        fs::write(cert_dir.join("student01.key"), b"ORIGINAL-KEY").unwrap();
        let dest = kube_dir.join("config");
        fs::write(&dest, b"original-config-bytes").unwrap();

        // Backup failure leaves active config, key, and directory clean.
        let err = install_kubeconfig_bytes_with(
            &dest,
            b"new-config-bytes",
            |_, _, _| Err(io::Error::new(io::ErrorKind::PermissionDenied, "backup failed").into()),
            |_, _| panic!("rename must not run after backup failure"),
        )
        .unwrap_err();
        assert!(matches!(err, ThumedError::Io(_)));
        assert_eq!(fs::read(&dest).unwrap(), b"original-config-bytes");
        assert_eq!(
            fs::read(cert_dir.join("student01.key")).unwrap(),
            b"ORIGINAL-KEY"
        );
        // Temp file cleaned up.
        assert_eq!(fs::read_dir(&kube_dir).unwrap().count(), 2);

        // Rename failure cleans up temp file AND backup, leaving active config untouched.
        let err = install_kubeconfig_bytes_with(
            &dest,
            b"new-config-bytes",
            backup_existing_file,
            |_, _| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rename failed").into()),
        )
        .unwrap_err();
        assert!(matches!(err, ThumedError::Io(_)));
        assert_eq!(fs::read(&dest).unwrap(), b"original-config-bytes");
        assert_eq!(
            fs::read(cert_dir.join("student01.key")).unwrap(),
            b"ORIGINAL-KEY"
        );
        assert_eq!(fs::read_dir(&kube_dir).unwrap().count(), 2);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_exec_auth_ambiguous_matches_missing_certs_and_unsafe_paths() {
        let dir = unique_dir("rejections");
        let dest = dir.join(".kube/config");

        // 1. Unsupported `exec` auth mechanism is rejected.
        let exec_zip = dir.join("exec.zip");
        let exec_cfg = r#"apiVersion: v1
kind: Config
current-context: bad@med
clusters:
- name: med
  cluster:
    server: https://166.111.153.65:6443
contexts:
- name: bad@med
  context:
    cluster: med
    user: bad
users:
- name: bad
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: /bin/sh
"#;
        create_zip(&exec_zip, &[("config", exec_cfg.as_bytes())]);
        assert!(matches!(
            import_zip(&exec_zip, &dest),
            Err(ThumedError::Invalid(Invalid::ConfigArchive))
        ));

        // 2. Ambiguous cert matches are rejected instead of guessing.
        let ambig_zip = dir.join("ambig.zip");
        let cfg = sample_config("u", "u/ca.crt", "u/u.crt", "u/u.key");
        create_zip(
            &ambig_zip,
            &[
                ("out/u/config", cfg.as_bytes()),
                ("out/u/ca.crt", b"CA-1"),
                ("u/ca.crt", b"CA-2"),
                ("out/u/u.crt", b"CERT"),
                ("out/u/u.key", b"KEY"),
            ],
        );
        assert!(matches!(
            import_zip(&ambig_zip, &dest),
            Err(ThumedError::Invalid(Invalid::ConfigArchive))
        ));

        // 3. Missing referenced cert fails cleanly without creating destination.
        let missing_cert_zip = dir.join("missing_cert.zip");
        create_zip(
            &missing_cert_zip,
            &[
                ("out/u/config", cfg.as_bytes()),
                ("out/u/ca.crt", b"CA"),
                ("out/u/u.crt", b"CERT"),
            ],
        );
        assert!(matches!(
            import_zip(&missing_cert_zip, &dest),
            Err(ThumedError::Invalid(Invalid::MissingBundleCert))
        ));
        assert!(!dest.exists());

        // 4. Path traversal in kubeconfig reference is rejected.
        let traversal_zip = dir.join("traversal.zip");
        let bad_cfg = sample_config("u", "../etc/passwd", "u/u.crt", "u/u.key");
        create_zip(
            &traversal_zip,
            &[
                ("out/u/config", bad_cfg.as_bytes()),
                ("out/u/u.crt", b"CERT"),
                ("out/u/u.key", b"KEY"),
            ],
        );
        assert!(matches!(
            import_zip(&traversal_zip, &dest),
            Err(ThumedError::Invalid(Invalid::UnsafeBundlePath))
        ));

        // 5. Missing ZIP file returns ConfigSourceNotFound.
        assert!(matches!(
            import_zip(&dir.join("does_not_exist.zip"), &dest),
            Err(ThumedError::Invalid(Invalid::ConfigSourceNotFound))
        ));

        // 6. Oversized decompressed entry is rejected regardless of compression ratio.
        let bomb_zip = dir.join("bomb.zip");
        let oversized = vec![b'A'; MAX_ENTRY_BYTES + 16];
        create_zip(&bomb_zip, &[("config", &oversized)]);
        assert!(matches!(
            import_zip(&bomb_zip, &dest),
            Err(ThumedError::Invalid(Invalid::ConfigArchive))
        ));

        // 7. Multiple `config` files in one archive are rejected as ambiguous.
        let dup_cfg_zip = dir.join("dup_cfg.zip");
        create_zip(
            &dup_cfg_zip,
            &[
                ("a/config", cfg.as_bytes()),
                ("b/config", cfg.as_bytes()),
                ("u/ca.crt", b"CA"),
                ("u/u.crt", b"CERT"),
                ("u/u.key", b"KEY"),
            ],
        );
        assert!(matches!(
            import_zip(&dup_cfg_zip, &dest),
            Err(ThumedError::Invalid(Invalid::ConfigArchive))
        ));

        // 8. Symlink entry inside a ZIP archive is rejected.
        let symlink_zip = dir.join("symlink_entry.zip");
        {
            let file = File::create(&symlink_zip).unwrap();
            let mut writer = ZipWriter::new(file);
            let sym_opts =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer
                .add_symlink("out/u/ca.crt", "/etc/passwd", sym_opts)
                .unwrap();
            writer.finish().unwrap();
        }
        assert!(matches!(
            import_zip(&symlink_zip, &dest),
            Err(ThumedError::Invalid(Invalid::UnsafeBundlePath))
        ));

        // 9. Duplicate key fields (both file and inline data) are rejected.
        let dup_field_zip = dir.join("dup_field.zip");
        let dup_field_cfg = format!(
            r#"apiVersion: v1
kind: Config
current-context: u@med
clusters:
- name: med
  cluster:
    server: https://166.111.153.65:6443
contexts:
- name: u@med
  context:
    cluster: med
    user: u
users:
- name: u
  user:
    client-certificate-data: {}
    client-key: u/u.key
    client-key-data: {}
"#,
            BASE64_STANDARD.encode(b"CERT"),
            BASE64_STANDARD.encode(b"KEY"),
        );
        create_zip(
            &dup_field_zip,
            &[("config", dup_field_cfg.as_bytes()), ("u/u.key", b"KEY")],
        );
        assert!(matches!(
            import_zip(&dup_field_zip, &dest),
            Err(ThumedError::Invalid(Invalid::ConfigArchive))
        ));

        // 10. Oversized archive file is rejected before parsing its ZIP central directory.
        let huge_file = dir.join("huge.zip");
        {
            let f = File::create(&huge_file).unwrap();
            f.set_len(MAX_ARCHIVE_BYTES + 1).unwrap();
        }
        assert!(matches!(
            import_zip(&huge_file, &dest),
            Err(ThumedError::Invalid(Invalid::ConfigArchive))
        ));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn generated_kubeconfig_is_accepted_by_kubectl_when_available() {
        let dir = unique_dir("kubectl_e2e");
        let zip_path = dir.join("student01_20260425.zip");
        let cfg = sample_config(
            "student01",
            "student01/ca.crt",
            "student01/student01.crt",
            "student01/student01.key",
        );
        create_zip(
            &zip_path,
            &[
                ("out/student01/ca.crt", b"SYNTHETIC-CA"),
                ("out/student01/student01.crt", b"SYNTHETIC-CERT"),
                ("out/student01/student01.key", b"SYNTHETIC-KEY"),
                ("out/student01/config", cfg.as_bytes()),
            ],
        );
        let dest = dir.join(".kube/config");
        import_zip(&zip_path, &dest).unwrap();

        match std::process::Command::new("kubectl")
            .arg("--kubeconfig")
            .arg(&dest)
            .args([
                "config",
                "view",
                "--minify",
                "--flatten",
                "-o",
                concat!(
                    "jsonpath={.current-context}{\"\\n\"}{.contexts[0].context.user}",
                    "{\"\\n\"}{.clusters[0].cluster.server}{\"\\n\"}{.contexts[0].context.namespace}"
                ),
            ])
            .output()
        {
            Ok(output) => {
                assert!(
                    output.status.success(),
                    "kubectl rejected imported kubeconfig: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert_eq!(
                    stdout,
                    "student01@med.thu\nstudent01\nhttps://166.111.153.65:6443\nlanxlab-student01"
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // CI check runners may not install kubectl; structural tests cover parsing.
            }
            Err(error) => panic!("unexpected error invoking kubectl: {}", error),
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_destination_without_following_it() {
        let dir = unique_dir("symlink");
        let target = dir.join("outside-target");
        fs::write(&target, b"sensitive").unwrap();

        let kube_dir = dir.join(".kube");
        fs::create_dir_all(&kube_dir).unwrap();
        let dest = kube_dir.join("config");
        std::os::unix::fs::symlink(&target, &dest).unwrap();

        let err = install_kubeconfig_bytes(&dest, b"new-config").unwrap_err();
        assert!(matches!(
            err,
            ThumedError::Invalid(Invalid::UnsafeBundlePath)
        ));
        assert_eq!(fs::read(&target).unwrap(), b"sensitive");

        fs::remove_dir_all(dir).unwrap();
    }
}
