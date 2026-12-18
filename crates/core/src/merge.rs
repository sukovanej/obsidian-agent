use crate::VaultPath;

/// Three-way merge of text files. Returns the merged text, or the text with
/// conflict markers if both sides changed the same lines.
pub fn merge_text(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    diffy::merge(base, ours, theirs)
}

/// Where to park a local copy that lost a conflict:
/// `Folder/Note (conflict macbook 2026-12-17 1830).md`.
pub fn conflict_path(path: &VaultPath, device: &str, stamp: &str) -> VaultPath {
    let s = path.as_str();
    let (dir, name) = match s.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, s),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    };
    let device: String = device
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let dir = dir.map(|d| format!("{d}/")).unwrap_or_default();
    let ext = ext.map(|e| format!(".{e}")).unwrap_or_default();
    let out = format!("{dir}{stem} (conflict {device} {stamp}){ext}");
    VaultPath::new(&out).expect("derived from a valid path")
}
