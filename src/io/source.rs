use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::io::archive::read_archive_entry;

/// Полный перечень популярных растровых, векторных и RAW-форматов (Этапы 1–5).
pub const ALL_IMAGE_EXTENSIONS: &[&str] = &[
    // Базовые растровые и анимационные форматы
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff", "tif", "ico", "tga", "qoi", "pnm", "ppm",
    "pgm", "pbm",
    // Векторные и многослойные форматы
    "svg", "svgz", "psd",
    // Современные контейнеры
    "avif", "heic", "heif", "jxr", "dds",
    // Популярные RAW-форматы фотокамер
    "cr2", "cr3", "nef", "arw", "dng", "raf", "orf", "rw2",
];

/// Поддерживаемые расширения архивов для потокового чтения в память.
pub const ARCHIVE_EXTENSIONS: &[&str] = &[
    "zip", "cbz", "7z", "rar", "cbr", "tar", "tgz", "gz",
];

/// Поддерживаемые расширения файлов сцен и проектов (`RefLoupe .rfb` и `PureRef .pur`).
pub const PROJECT_EXTENSIONS: &[&str] = &["rfb", "pur"];

static NEXT_EMBEDDED_ID: AtomicU64 = AtomicU64::new(1);
static EMBEDDED_ASSET_STORE: OnceLock<RwLock<HashMap<u64, Arc<Vec<u8>>>>> = OnceLock::new();

fn embedded_store() -> &'static RwLock<HashMap<u64, Arc<Vec<u8>>>> {
    EMBEDDED_ASSET_STORE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Регистрирует встроенный бинарный буфер изображения (из автономного проекта `.rfb` или файла `.pur`)
/// и возвращает лёгкий `MediaSource::Embedded` для мгновенного доступа из рендерера, конвертера и экспорта 1:1.
pub fn register_embedded_asset(label: String, ext: String, bytes: Vec<u8>) -> MediaSource {
    let id = NEXT_EMBEDDED_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = embedded_store().write() {
        guard.insert(id, Arc::new(bytes));
    }
    MediaSource::Embedded {
        id,
        label,
        ext: ext.to_ascii_lowercase(),
    }
}

pub fn read_embedded_asset(id: u64) -> anyhow::Result<Arc<Vec<u8>>> {
    let guard = embedded_store()
        .read()
        .map_err(|_| anyhow::anyhow!("Блокировка хранилища встроенных ресурсов"))?;
    guard
        .get(&id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Встроенный ресурс #{} не найден в памяти", id))
}

fn retain_embedded_assets_in_map(
    store: &mut HashMap<u64, Arc<Vec<u8>>>,
    live_ids: &HashSet<u64>,
) -> usize {
    let before = store.len();
    store.retain(|id, _| live_ids.contains(id));
    before.saturating_sub(store.len())
}

/// Освобождает из оперативной памяти все встроенные буферы `.rfb`/`.pur`, на которые больше нет ссылок
/// (ни на активном Холсте, ни в стеке Undo/Redo, ни в Просмотрщике). Возвращает число удалённых записей.
pub fn retain_embedded_assets(live_ids: &HashSet<u64>) -> usize {
    let Ok(mut guard) = embedded_store().write() else {
        return 0;
    };
    retain_embedded_assets_in_map(&mut guard, live_ids)
}

/// Тип файла проекта.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectFileKind {
    RefLoupeRfb,
    PureRefPur,
}

pub fn detect_project_kind(path: &Path) -> Option<ProjectFileKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "rfb" => Some(ProjectFileKind::RefLoupeRfb),
        "pur" => Some(ProjectFileKind::PureRefPur),
        _ => None,
    }
}

pub fn is_project_file_path(path: &Path) -> bool {
    detect_project_kind(path).is_some()
}

/// Тип архивного контейнера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    SevenZ,
    Tar,
    TarGz,
    Rar,
}

/// Определяет тип архива по пути к файлу (включая двойное расширение `.tar.gz`).
pub fn detect_archive_kind(path: &Path) -> Option<ArchiveKind> {
    let file_name = path.file_name()?.to_str()?.to_ascii_lowercase();

    if file_name.ends_with(".tar.gz") || file_name.ends_with(".tgz") {
        return Some(ArchiveKind::TarGz);
    }

    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "zip" | "cbz" => Some(ArchiveKind::Zip),
        "7z" => Some(ArchiveKind::SevenZ),
        "tar" => Some(ArchiveKind::Tar),
        "rar" | "cbr" => Some(ArchiveKind::Rar),
        _ => None,
    }
}

pub fn is_supported_archive_path(path: &Path) -> bool {
    detect_archive_kind(path).is_some()
}

/// Проверяет имя файла (на диске или внутри архива), отсекая служебный мусор `__MACOSX` и `._*`.
pub fn is_supported_image_name(entry_or_name: &str) -> bool {
    let normalized = entry_or_name.replace('\\', "/");
    for segment in normalized.split('/') {
        if segment == "__MACOSX" {
            return false;
        }
    }

    let Some(base_name) = normalized.rsplit('/').next() else {
        return false;
    };
    if base_name.is_empty() || base_name.starts_with("._") {
        return false;
    }

    let Some((_, ext)) = base_name.rsplit_once('.') else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    ALL_IMAGE_EXTENSIONS.contains(&lower.as_str())
}

pub fn is_supported_image_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(is_supported_image_name)
        .unwrap_or(false)
}

/// Универсальный адрес источника изображения (файл на диске, запись в архиве, встроенный блок `.rfb`/`.pur` или буфер обмена).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MediaSource {
    DiskFile(PathBuf),
    ArchiveEntry {
        archive: PathBuf,
        entry: String,
    },
    Embedded {
        id: u64,
        label: String,
        ext: String,
    },
    Clipboard {
        id: usize,
        label: String,
    },
}

impl MediaSource {
    /// Возвращает идентификатор встроенного ресурса в памяти (`Embedded`), если источник хранится в сцене.
    pub fn embedded_id(&self) -> Option<u64> {
        match self {
            MediaSource::Embedded { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// Короткое имя кадра для верхней панели.
    pub fn display_name(&self) -> String {
        match self {
            MediaSource::DiskFile(path) => path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("изображение")
                .to_string(),
            MediaSource::ArchiveEntry { entry, .. } => entry
                .replace('\\', "/")
                .rsplit('/')
                .next()
                .unwrap_or(entry.as_str())
                .to_string(),
            MediaSource::Embedded { label, .. } | MediaSource::Clipboard { label, .. } => {
                label.clone()
            }
        }
    }

    /// Полное строковое описание пути (для боковой шторки метаданных).
    pub fn full_display_path(&self) -> String {
        match self {
            MediaSource::DiskFile(path) => path.to_string_lossy().into_owned(),
            MediaSource::ArchiveEntry { archive, entry } => {
                format!("{} :: {}", archive.to_string_lossy(), entry)
            }
            MediaSource::Embedded { label, .. } => format!("Встроено в сцену :: {}", label),
            MediaSource::Clipboard { label, .. } => label.clone(),
        }
    }

    /// Нижнее расширение источника (`jpg`, `cr3`, `psd`, `svg` и т.д.).
    pub fn extension_lower(&self) -> String {
        match self {
            MediaSource::DiskFile(path) => path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default(),
            MediaSource::ArchiveEntry { entry, .. } => entry
                .rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase())
                .unwrap_or_default(),
            MediaSource::Embedded { ext, .. } => ext.clone(),
            MediaSource::Clipboard { .. } => "png".to_string(),
        }
    }

    /// Метка контейнера для статусной плашки (`Архив`, `Проект` или `Буфер`).
    pub fn source_badge(&self) -> Option<&'static str> {
        match self {
            MediaSource::DiskFile(_) => None,
            MediaSource::ArchiveEntry { .. } => Some("Архив"),
            MediaSource::Embedded { .. } => Some("Проект"),
            MediaSource::Clipboard { .. } => Some("Буфер"),
        }
    }

    /// Представление в виде `PathBuf` для совместимости с интерфейсом.
    pub fn to_virtual_path(&self) -> PathBuf {
        match self {
            MediaSource::DiskFile(p) => p.clone(),
            MediaSource::ArchiveEntry { archive, entry } => {
                PathBuf::from(format!("{}::{}", archive.to_string_lossy(), entry))
            }
            MediaSource::Embedded { label, .. } | MediaSource::Clipboard { label, .. } => {
                PathBuf::from(label)
            }
        }
    }

    /// Потоково читает сырые байты источника строго в режиме `Read-Only` без временных файлов.
    pub fn read_bytes(&self) -> anyhow::Result<Arc<Vec<u8>>> {
        match self {
            MediaSource::DiskFile(path) => Ok(Arc::new(std::fs::read(path)?)),
            MediaSource::ArchiveEntry { archive, entry } => read_archive_entry(archive, entry),
            MediaSource::Embedded { id, .. } => read_embedded_asset(*id),
            MediaSource::Clipboard { .. } => {
                anyhow::bail!("Кадр из буфера обмена хранится напрямую в RGBA-памяти")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_archive_and_project_kinds() {
        assert_eq!(
            detect_archive_kind(Path::new("refs.zip")),
            Some(ArchiveKind::Zip)
        );
        assert_eq!(
            detect_project_kind(Path::new("board.rfb")),
            Some(ProjectFileKind::RefLoupeRfb)
        );
        assert_eq!(
            detect_project_kind(Path::new("character.PUR")),
            Some(ProjectFileKind::PureRefPur)
        );
    }

    #[test]
    fn test_embedded_asset_roundtrip() {
        let src = register_embedded_asset("pose.png".to_string(), "png".to_string(), vec![1, 2, 3, 4]);
        let bytes = src.read_bytes().unwrap();
        assert_eq!(bytes.as_slice(), &[1, 2, 3, 4]);
        assert_eq!(src.extension_lower(), "png");
    }

    #[test]
    fn test_retain_embedded_assets_reclaims_unused_entries() {
        // Тестируем на изолированном хранилище, чтобы не мешать параллельным тестам .pur / .rfb
        let mut store: HashMap<u64, Arc<Vec<u8>>> = HashMap::new();
        store.insert(101, Arc::new(vec![10, 20]));
        store.insert(202, Arc::new(vec![30, 40]));
        store.insert(303, Arc::new(vec![50, 60]));

        let mut live = HashSet::new();
        live.insert(101);
        let removed = retain_embedded_assets_in_map(&mut store, &live);
        assert_eq!(removed, 2);
        assert!(store.contains_key(&101));
        assert!(!store.contains_key(&202));
        assert!(!store.contains_key(&303));
    }
}
