use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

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

/// Временный файл реконструированной базы SQLite 3 для сцен PureRef 2.x (9 ГБ+ без хранения оригиналов в RAM).
/// Хранит небольшой пул read-only подключений и автоматически удаляет временный файл с диска,
/// как только все ссылки на карточки этой сцены освобождаются.
pub struct Pur2SqliteBacking {
    path: PathBuf,
    conn_pool: Mutex<Vec<Connection>>,
}

impl std::fmt::Debug for Pur2SqliteBacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pur2SqliteBacking")
            .field("path", &self.path)
            .finish()
    }
}

impl Pur2SqliteBacking {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            conn_pool: Mutex::new(Vec::new()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn checkout_connection(&self) -> anyhow::Result<Connection> {
        if let Ok(mut pool) = self.conn_pool.lock() {
            if let Some(conn) = pool.pop() {
                return Ok(conn);
            }
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(conn)
    }

    fn return_connection(&self, conn: Connection) {
        if let Ok(mut pool) = self.conn_pool.lock() {
            if pool.len() < 8 {
                pool.push(conn);
            }
        }
    }

    /// Читает сырые байты изображения `image_id` напрямую с диска из таблицы `images` без загрузки всей базы в RAM.
    pub fn read_image_blob(&self, image_id: i64) -> anyhow::Result<Vec<u8>> {
        let conn = self.checkout_connection()?;
        let res = (|| -> anyhow::Result<Vec<u8>> {
            let mut stmt = conn.prepare_cached("SELECT data FROM images WHERE id = ?1")?;
            let bytes = stmt.query_row([image_id], |row| {
                let data_opt = match row.get_ref(0)? {
                    ValueRef::Blob(b) => Some(b.to_vec()),
                    ValueRef::Text(utf8_bytes) => std::str::from_utf8(utf8_bytes)
                        .ok()
                        .map(|s| s.chars().map(|ch| ch as u8).collect()),
                    _ => None,
                };
                Ok(data_opt)
            })?;
            bytes.ok_or_else(|| {
                anyhow::anyhow!("Пустой BLOB изображения #{} в базе PureRef 2.x", image_id)
            })
        })();
        self.return_connection(conn);
        res
    }
}

impl Drop for Pur2SqliteBacking {
    fn drop(&mut self) {
        // На Windows необходимо закрыть все открытые SQLite-подключения ДО удаления файла с диска
        if let Ok(mut pool) = self.conn_pool.lock() {
            pool.clear();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Удаляет при запуске программы осиротевшие временные базы `refloupe_pur2_<other_pid>_*.sqlite`
/// от предыдущих аварийно завершённых сеансов, не трогая файлы текущего процесса.
pub fn cleanup_stale_pur2_temp_files() {
    let my_prefix = format!("refloupe_pur2_{}_", std::process::id());
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with("refloupe_pur2_")
            && name_str.ends_with(".sqlite")
            && !name_str.starts_with(&my_prefix)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[derive(Clone)]
enum EmbeddedAssetBacking {
    Memory(Arc<Vec<u8>>),
    Pur2Sqlite {
        db: Arc<Pur2SqliteBacking>,
        image_id: i64,
    },
}

static NEXT_EMBEDDED_ID: AtomicU64 = AtomicU64::new(1);
static EMBEDDED_ASSET_STORE: OnceLock<RwLock<HashMap<u64, EmbeddedAssetBacking>>> = OnceLock::new();

fn embedded_store() -> &'static RwLock<HashMap<u64, EmbeddedAssetBacking>> {
    EMBEDDED_ASSET_STORE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Регистрирует встроенный бинарный буфер изображения (из автономного проекта `.rfb` или файла `.pur` 1.x)
/// и возвращает лёгкий `MediaSource::Embedded` для мгновенного доступа из рендерера, конвертера и экспорта 1:1.
pub fn register_embedded_asset(label: String, ext: String, bytes: Vec<u8>) -> MediaSource {
    let id = NEXT_EMBEDDED_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = embedded_store().write() {
        guard.insert(id, EmbeddedAssetBacking::Memory(Arc::new(bytes)));
    }
    MediaSource::Embedded {
        id,
        label,
        ext: ext.to_ascii_lowercase(),
    }
}

/// Регистрирует дисковую ссылку на изображение внутри реконструированной базы SQLite 3 PureRef 2.x:
/// не удерживает оригинальные мегабайты/гигабайты в RAM, читает кадр с диска строго по запросу,
/// а временная база удаляется автоматически после выгрузки сцены.
pub fn register_pur2_sqlite_asset(
    label: String,
    ext: String,
    db: Arc<Pur2SqliteBacking>,
    image_id: i64,
) -> MediaSource {
    let id = NEXT_EMBEDDED_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = embedded_store().write() {
        guard.insert(id, EmbeddedAssetBacking::Pur2Sqlite { db, image_id });
    }
    MediaSource::Embedded {
        id,
        label,
        ext: ext.to_ascii_lowercase(),
    }
}

pub fn read_embedded_asset(id: u64) -> anyhow::Result<Arc<Vec<u8>>> {
    let backing = {
        let guard = embedded_store()
            .read()
            .map_err(|_| anyhow::anyhow!("Блокировка хранилища встроенных ресурсов"))?;
        guard
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Встроенный ресурс #{} не найден в памяти", id))?
    };

    match backing {
        EmbeddedAssetBacking::Memory(bytes) => Ok(bytes),
        EmbeddedAssetBacking::Pur2Sqlite { db, image_id } => {
            let raw = db.read_image_blob(image_id)?;
            Ok(Arc::new(raw))
        }
    }
}

fn retain_embedded_assets_in_map(
    store: &mut HashMap<u64, EmbeddedAssetBacking>,
    live_ids: &HashSet<u64>,
) -> usize {
    let before = store.len();
    store.retain(|id, _| live_ids.contains(id));
    before.saturating_sub(store.len())
}

/// Освобождает из оперативной памяти и дискового кэша все встроенные ресурсы `.rfb`/`.pur`, на которые больше нет ссылок
/// (ни на активном Холсте, ни в стеке Undo/Redo, ни в Просмотрщике). Возвращает число удалённых записей.
pub fn retain_embedded_assets(live_ids: &HashSet<u64>) -> usize {
    let Ok(mut guard) = embedded_store().write() else {
        return 0;
    };
    retain_embedded_assets_in_map(&mut guard, live_ids)
}

/// Полностью очищает хранилище встроенных ресурсов перед выходом из программы,
/// немедленно закрывая и удаляя временные файлы SQLite-баз PureRef 2.x.
pub fn clear_all_embedded_assets() {
    if let Ok(mut guard) = embedded_store().write() {
        guard.clear();
    }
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

    /// Потоково читает сырые байты источника строго в режиме `Read-Only` без дублирования гигабайтов в RAM.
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
        let mut store: HashMap<u64, EmbeddedAssetBacking> = HashMap::new();
        store.insert(101, EmbeddedAssetBacking::Memory(Arc::new(vec![10, 20])));
        store.insert(202, EmbeddedAssetBacking::Memory(Arc::new(vec![30, 40])));
        store.insert(303, EmbeddedAssetBacking::Memory(Arc::new(vec![50, 60])));

        let mut live = HashSet::new();
        live.insert(101);
        let removed = retain_embedded_assets_in_map(&mut store, &live);
        assert_eq!(removed, 2);
        assert!(store.contains_key(&101));
        assert!(!store.contains_key(&202));
        assert!(!store.contains_key(&303));
    }

    #[test]
    fn test_pur2_sqlite_backing_reads_blob_from_disk_and_deletes_temp_file_on_drop() {
        let tmp_path = std::env::temp_dir().join(format!(
            "refloupe_pur2_unit_backing_{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp_path);
        {
            let conn = Connection::open(&tmp_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE images (id INTEGER PRIMARY KEY, data BLOB);
                 INSERT INTO images (id, data) VALUES (7, X'FFD8FFE000104A464946');",
            )
            .unwrap();
        }
        assert!(tmp_path.exists());

        {
            let backing = Pur2SqliteBacking::new(tmp_path.clone());
            let payload = backing.read_image_blob(7).unwrap();
            assert_eq!(payload, vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46]);
        }

        // После освобождения последнего Arc временный файл SQLite автоматически удалён (даже на Windows!)
        assert!(!tmp_path.exists());
    }
}
