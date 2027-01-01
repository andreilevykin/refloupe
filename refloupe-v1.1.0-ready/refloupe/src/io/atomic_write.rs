use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::io::source::MediaSource;
use crate::platform::explorer_order::normalize_path_key;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Проверяет, указывают ли два пути на один и тот же файл на диске
/// (даже если `candidate_dest` ещё не создан или передан в другом регистре / относительным путём).
pub fn paths_refer_to_same_file(existing_source: &Path, candidate_dest: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(m1), Ok(m2)) = (fs::metadata(existing_source), fs::metadata(candidate_dest)) {
            if m1.dev() == m2.dev() && m1.ino() == m2.ino() {
                return true;
            }
        }
    }

    let key_src = normalized_candidate_key(existing_source);
    let key_dst = normalized_candidate_key(candidate_dest);
    !key_src.is_empty() && key_src == key_dst
}

fn normalized_candidate_key(path: &Path) -> String {
    if path.exists() {
        return normalize_path_key(path);
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };

    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        let parent_norm = if parent.as_os_str().is_empty() {
            normalize_path_key(Path::new("."))
        } else {
            normalize_path_key(parent)
        };
        let sep = std::path::MAIN_SEPARATOR;
        format!(
            "{}{}{}",
            parent_norm.trim_end_matches(['\\', '/']),
            sep,
            name.to_string_lossy().to_lowercase()
        )
    } else {
        normalize_path_key(&abs)
    }
}

/// Блокирует перезапись исходного файла или архива (`Read-Only`).
pub fn ensure_not_same_as_source(source: &MediaSource, dest_path: &Path) -> anyhow::Result<()> {
    let protected_path: Option<&Path> = match source {
        MediaSource::DiskFile(p) => Some(p.as_path()),
        MediaSource::ArchiveEntry { archive, .. } => Some(archive.as_path()),
        MediaSource::Embedded { .. } | MediaSource::Clipboard { .. } => None,
    };

    if let Some(src_path) = protected_path {
        if paths_refer_to_same_file(src_path, dest_path) {
            let name = src_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("исходный файл");
            anyhow::bail!(
                "Защита Read-Only: путь сохранения совпадает с исходником «{}». Выберите другое имя файла.",
                name
            );
        }
    }
    Ok(())
}

/// Блокирует перезапись любого из исходных файлов/архивов коллекции (например, карточек на холсте).
pub fn ensure_not_in_sources<'a, I>(sources: I, dest_path: &Path) -> anyhow::Result<()>
where
    I: IntoIterator<Item = &'a MediaSource>,
{
    for src in sources {
        ensure_not_same_as_source(src, dest_path)?;
    }
    Ok(())
}

/// RAII-хранитель временного файла в той же папке, что и целевой файл.
/// При ошибке до `commit()` автоматически удаляет временный файл в `Drop`.
pub struct TempSiblingPath {
    tmp_path: PathBuf,
    dest_path: PathBuf,
    committed: bool,
}

impl TempSiblingPath {
    pub fn for_target(dest_path: &Path) -> anyhow::Result<Self> {
        let parent = dest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let base_name = dest_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{}.refloupe-tmp-{}-{}", base_name, pid, seq);
        let tmp_path = parent.join(tmp_name);

        if tmp_path.exists() {
            let _ = fs::remove_file(&tmp_path);
        }

        Ok(Self {
            tmp_path,
            dest_path: dest_path.to_path_buf(),
            committed: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.tmp_path
    }

    /// Синхронизирует данные на диск и атомарно заменяет `dest_path` через `std::fs::rename`
    /// без предварительного удаления старого файла.
    pub fn commit(mut self) -> anyhow::Result<()> {
        if let Ok(f) = File::open(&self.tmp_path) {
            let _ = f.sync_all();
        }
        fs::rename(&self.tmp_path, &self.dest_path)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TempSiblingPath {
    fn drop(&mut self) {
        if !self.committed && self.tmp_path.exists() {
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

/// Атомарно записывает буфер `data` в `dest_path` через временный файл + `sync_all` + `rename`.
pub fn atomic_write_bytes(dest_path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let guard = TempSiblingPath::for_target(dest_path)?;
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(guard.path())?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    guard.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_only_guard_blocks_overwriting_original_file() {
        let dir = std::env::temp_dir();
        let orig = dir.join("refloupe_readonly_orig_test.png");
        fs::write(&orig, b"ORIGINAL_PIXELS").unwrap();

        let src = MediaSource::DiskFile(orig.clone());
        let err = ensure_not_same_as_source(&src, &orig).unwrap_err();
        assert!(err.to_string().contains("Read-Only"));

        let copy_path = dir.join("refloupe_readonly_copy_test.png");
        assert!(ensure_not_same_as_source(&src, &copy_path).is_ok());

        let _ = fs::remove_file(&orig);
    }

    #[test]
    fn test_atomic_write_replaces_existing_file_cleanly() {
        let target = std::env::temp_dir().join("refloupe_atomic_replace_test.bin");
        atomic_write_bytes(&target, b"version_1").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"version_1");

        atomic_write_bytes(&target, b"version_2_updated").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"version_2_updated");

        let _ = fs::remove_file(&target);
    }
}
