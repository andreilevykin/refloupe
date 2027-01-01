use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use flate2::read::GzDecoder;
use lru::LruCache;
use sevenz_rust::{Password, SevenZReader};

use crate::io::source::{detect_archive_kind, is_supported_image_name, ArchiveKind, MediaSource};
use crate::platform::explorer_order::natural_relative_path_cmp;

type ArchiveCacheKey = (PathBuf, String);

/// Потокобезопасный LRU-кэш извлечённых из архивов файлов (чтобы листание `←`/`→` в 7z/RAR/TAR не распаковывало повторно).
static ARCHIVE_BYTE_CACHE: OnceLock<Mutex<LruCache<ArchiveCacheKey, Arc<Vec<u8>>>>> =
    OnceLock::new();

const MAX_CACHED_ARCHIVE_ENTRIES: usize = 24;
const MAX_SINGLE_CACHED_BYTES: usize = 64 * 1024 * 1024;

fn archive_cache() -> &'static Mutex<LruCache<ArchiveCacheKey, Arc<Vec<u8>>>> {
    ARCHIVE_BYTE_CACHE.get_or_init(|| {
        let cap = NonZeroUsize::new(MAX_CACHED_ARCHIVE_ENTRIES).expect("non-zero capacity");
        Mutex::new(LruCache::new(cap))
    })
}

fn cache_put(archive: &Path, entry: &str, data: &Arc<Vec<u8>>) {
    if data.len() <= MAX_SINGLE_CACHED_BYTES {
        if let Ok(mut guard) = archive_cache().lock() {
            guard.put((archive.to_path_buf(), entry.to_string()), Arc::clone(data));
        }
    }
}

/// Запись оглавления архива с точным распакованным размером в байтах (без распаковки пикселей).
#[derive(Debug, Clone)]
pub struct ArchiveImageMeta {
    pub entry: String,
    pub size_bytes: u64,
}

/// Быстро читает оглавление архива (`ZIP`, `7z`, `TAR`, `TAR.GZ`, `RAR`) с размерами каждого изображения
/// в естественном порядке Проводника Windows (без распаковки тел файлов).
pub fn list_archive_images_with_sizes(
    archive_path: &Path,
) -> anyhow::Result<Vec<ArchiveImageMeta>> {
    let kind = detect_archive_kind(archive_path)
        .ok_or_else(|| anyhow::anyhow!("Неподдерживаемый формат архива"))?;

    let mut entries: Vec<ArchiveImageMeta> = match kind {
        ArchiveKind::Zip => list_zip_entries_with_sizes(archive_path)?,
        ArchiveKind::SevenZ => list_sevenz_entries_with_sizes(archive_path)?,
        ArchiveKind::Tar => list_tar_entries_with_sizes(BufReader::new(File::open(archive_path)?))?,
        ArchiveKind::TarGz => {
            let gz = GzDecoder::new(BufReader::new(File::open(archive_path)?));
            list_tar_entries_with_sizes(gz)?
        }
        ArchiveKind::Rar => list_cli_archive_entries_with_sizes(archive_path)?,
    };

    entries.sort_by(|a, b| natural_relative_path_cmp(&a.entry, &b.entry));
    entries.dedup_by(|a, b| a.entry == b.entry);
    Ok(entries)
}

/// Быстро читает оглавление архива (`ZIP`, `7z`, `TAR`, `TAR.GZ`, `RAR`) без распаковки на диск
/// и возвращает список изображений в естественном порядке Проводника Windows.
pub fn list_archive_images(archive_path: &Path) -> anyhow::Result<Vec<MediaSource>> {
    let metas = list_archive_images_with_sizes(archive_path)?;
    Ok(metas
        .into_iter()
        .map(|m| MediaSource::ArchiveEntry {
            archive: archive_path.to_path_buf(),
            entry: m.entry,
        })
        .collect())
}

/// Извлекает один файл из архива напрямую в оперативную память (`Arc<Vec<u8>>`), используя LRU-кэш.
pub fn read_archive_entry(archive_path: &Path, entry_name: &str) -> anyhow::Result<Arc<Vec<u8>>> {
    let key = (archive_path.to_path_buf(), entry_name.to_string());
    if let Ok(mut guard) = archive_cache().lock() {
        if let Some(hit) = guard.get(&key) {
            return Ok(Arc::clone(hit));
        }
    }

    let kind = detect_archive_kind(archive_path)
        .ok_or_else(|| anyhow::anyhow!("Неподдерживаемый формат архива"))?;

    let raw_bytes = match kind {
        ArchiveKind::Zip => extract_zip_single(archive_path, entry_name)
            .or_else(|_| extract_cli_single(archive_path, entry_name))?,
        ArchiveKind::SevenZ => extract_sevenz_single(archive_path, entry_name)
            .or_else(|_| extract_cli_single(archive_path, entry_name))?,
        ArchiveKind::Tar => {
            extract_tar_single(BufReader::new(File::open(archive_path)?), entry_name)?
        }
        ArchiveKind::TarGz => {
            let gz = GzDecoder::new(BufReader::new(File::open(archive_path)?));
            extract_tar_single(gz, entry_name)?
        }
        ArchiveKind::Rar => extract_cli_single(archive_path, entry_name)?,
    };

    let arc = Arc::new(raw_bytes);
    cache_put(archive_path, entry_name, &arc);
    Ok(arc)
}

/// Потоково извлекает из архива только выбранный набор записей `allowed_entries` (или все, если `None`)
/// за один проход, без буферизации всего архива в RAM — позволяет останавливать импорт на конкретной картинке
/// внутри архива (например, на пороге 8 ГБ), не отбрасывая архив целиком.
pub fn stream_archive_selected_images<F>(
    archive_path: &Path,
    allowed_entries: Option<&HashSet<String>>,
    mut on_image: F,
) -> anyhow::Result<usize>
where
    F: FnMut(MediaSource, Arc<Vec<u8>>) -> bool,
{
    let kind = detect_archive_kind(archive_path)
        .ok_or_else(|| anyhow::anyhow!("Неподдерживаемый формат архива"))?;

    let is_allowed = |name: &str| -> bool {
        allowed_entries.map_or(true, |set| set.contains(name))
    };

    let mut count = 0usize;

    match kind {
        ArchiveKind::Zip => {
            let file = File::open(archive_path)?;
            let mut zip = zip::ZipArchive::new(BufReader::new(file))?;
            let mut indices_and_names: Vec<(usize, String)> = Vec::new();
            for i in 0..zip.len() {
                if let Ok(entry) = zip.by_index_raw(i) {
                    let name = entry.name().to_string();
                    if !name.ends_with('/')
                        && !name.ends_with('\\')
                        && is_supported_image_name(&name)
                        && is_allowed(&name)
                    {
                        indices_and_names.push((i, name));
                    }
                }
            }
            indices_and_names.sort_by(|a, b| natural_relative_path_cmp(&a.1, &b.1));

            for (idx, name) in indices_and_names {
                let mut entry = zip.by_index(idx)?;
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                let arc = Arc::new(buf);
                cache_put(archive_path, &name, &arc);
                count += 1;
                let src = MediaSource::ArchiveEntry {
                    archive: archive_path.to_path_buf(),
                    entry: name,
                };
                if !on_image(src, arc) {
                    break;
                }
            }
        }

        ArchiveKind::SevenZ => {
            let mut sz = SevenZReader::open(archive_path, Password::empty())
                .map_err(|e| anyhow::anyhow!("Ошибка открытия 7z: {}", e))?;
            let target_count = allowed_entries.map(|s| s.len());
            // Стримим файлы прямо в callback без накопления всех гигабайт архива в одном Vec
            sz.for_each_entries(|entry, reader| {
                let name = entry.name().to_string();
                if !entry.is_directory() && is_supported_image_name(&name) && is_allowed(&name) {
                    let mut buf = Vec::with_capacity(entry.size() as usize);
                    reader.read_to_end(&mut buf)?;
                    let arc = Arc::new(buf);
                    cache_put(archive_path, &name, &arc);
                    count += 1;
                    let src = MediaSource::ArchiveEntry {
                        archive: archive_path.to_path_buf(),
                        entry: name,
                    };
                    if !on_image(src, arc) {
                        return Ok(false);
                    }
                    if target_count.map_or(false, |lim| count >= lim) {
                        return Ok(false);
                    }
                }
                Ok(true)
            })
            .map_err(|e| anyhow::anyhow!("Ошибка чтения потока 7z: {}", e))?;
        }

        ArchiveKind::Tar => {
            count = stream_tar_entries(
                archive_path,
                BufReader::new(File::open(archive_path)?),
                allowed_entries,
                &mut on_image,
            )?;
        }

        ArchiveKind::TarGz => {
            let gz = GzDecoder::new(BufReader::new(File::open(archive_path)?));
            count = stream_tar_entries(archive_path, gz, allowed_entries, &mut on_image)?;
        }

        ArchiveKind::Rar => {
            let sources = list_archive_images(archive_path)?;
            for src in sources {
                if let MediaSource::ArchiveEntry { ref entry, .. } = src {
                    if !is_allowed(entry) {
                        continue;
                    }
                    let arc = read_archive_entry(archive_path, entry)?;
                    count += 1;
                    if !on_image(src, arc) {
                        break;
                    }
                }
            }
        }
    }

    Ok(count)
}

fn list_zip_entries_with_sizes(archive_path: &Path) -> anyhow::Result<Vec<ArchiveImageMeta>> {
    let file = File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file))?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        if let Ok(entry) = zip.by_index_raw(i) {
            let name = entry.name().to_string();
            if !name.ends_with('/') && !name.ends_with('\\') && is_supported_image_name(&name) {
                out.push(ArchiveImageMeta {
                    entry: name,
                    size_bytes: entry.size(),
                });
            }
        }
    }
    Ok(out)
}

fn extract_zip_single(archive_path: &Path, entry_name: &str) -> anyhow::Result<Vec<u8>> {
    let file = File::open(archive_path)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file))?;
    let mut entry = zip.by_name(entry_name)?;
    let mut buf = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut buf)?;
    Ok(buf)
}

fn list_sevenz_entries_with_sizes(archive_path: &Path) -> anyhow::Result<Vec<ArchiveImageMeta>> {
    let sz = SevenZReader::open(archive_path, Password::empty())
        .map_err(|e| anyhow::anyhow!("Ошибка чтения заголовка 7z: {}", e))?;
    let entries = sz
        .archive()
        .files
        .iter()
        .filter(|f| !f.is_directory() && is_supported_image_name(f.name()))
        .map(|f| ArchiveImageMeta {
            entry: f.name().to_string(),
            size_bytes: f.size(),
        })
        .collect();
    Ok(entries)
}

fn extract_sevenz_single(archive_path: &Path, target_name: &str) -> anyhow::Result<Vec<u8>> {
    let mut sz = SevenZReader::open(archive_path, Password::empty())
        .map_err(|e| anyhow::anyhow!("Ошибка открытия 7z: {}", e))?;
    let mut found: Option<Vec<u8>> = None;

    sz.for_each_entries(|entry, reader| {
        if !entry.is_directory() && entry.name() == target_name {
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf)?;
            found = Some(buf);
            return Ok(false);
        }
        Ok(true)
    })
    .map_err(|e| anyhow::anyhow!("Ошибка распаковки записи 7z: {}", e))?;

    found.ok_or_else(|| anyhow::anyhow!("Файл «{}» не найден внутри 7z", target_name))
}

fn list_tar_entries_with_sizes<R: Read>(reader: R) -> anyhow::Result<Vec<ArchiveImageMeta>> {
    let mut tar = tar::Archive::new(reader);
    let mut entries = Vec::new();
    for item in tar.entries()? {
        let entry = item?;
        if entry.header().entry_type().is_file() {
            let path_str = entry.path()?.to_string_lossy().into_owned();
            if is_supported_image_name(&path_str) {
                entries.push(ArchiveImageMeta {
                    entry: path_str,
                    size_bytes: entry.size(),
                });
            }
        }
    }
    Ok(entries)
}

fn extract_tar_single<R: Read>(reader: R, target_name: &str) -> anyhow::Result<Vec<u8>> {
    let mut tar = tar::Archive::new(reader);
    for item in tar.entries()? {
        let mut entry = item?;
        if entry.header().entry_type().is_file() {
            let path_str = entry.path()?.to_string_lossy().into_owned();
            if path_str == target_name {
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                return Ok(buf);
            }
        }
    }
    anyhow::bail!("Файл «{}» не найден в TAR-архиве", target_name)
}

fn stream_tar_entries<R, F>(
    archive_path: &Path,
    reader: R,
    allowed_entries: Option<&HashSet<String>>,
    on_image: &mut F,
) -> anyhow::Result<usize>
where
    R: Read,
    F: FnMut(MediaSource, Arc<Vec<u8>>) -> bool,
{
    let mut tar = tar::Archive::new(reader);
    let mut count = 0usize;
    let target_count = allowed_entries.map(|s| s.len());
    for item in tar.entries()? {
        let mut entry = item?;
        if entry.header().entry_type().is_file() {
            let name = entry.path()?.to_string_lossy().into_owned();
            if is_supported_image_name(&name)
                && allowed_entries.map_or(true, |set| set.contains(&name))
            {
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                let arc = Arc::new(buf);
                cache_put(archive_path, &name, &arc);
                count += 1;
                let src = MediaSource::ArchiveEntry {
                    archive: archive_path.to_path_buf(),
                    entry: name,
                };
                if !on_image(src, arc) {
                    break;
                }
                if target_count.map_or(false, |lim| count >= lim) {
                    break;
                }
            }
        }
    }
    Ok(count)
}

fn list_cli_archive_entries_with_sizes(archive_path: &Path) -> anyhow::Result<Vec<ArchiveImageMeta>> {
    let names = list_cli_archive_entries(archive_path)?;
    let total_file_bytes = std::fs::metadata(archive_path).map(|m| m.len()).unwrap_or(0);
    let est_each = if names.is_empty() {
        0
    } else {
        (total_file_bytes / names.len() as u64).max(1)
    };
    Ok(names
        .into_iter()
        .map(|entry| ArchiveImageMeta {
            entry,
            size_bytes: est_each,
        })
        .collect())
}

/// Потоковое чтение оглавления RAR (и нестандартных архивов) через встроенный в Windows `System32\tar.exe` (`libarchive`) или `7z.exe`.
fn list_cli_archive_entries(archive_path: &Path) -> anyhow::Result<Vec<String>> {
    // 1. Встроенный в Windows 10/11 bsdtar (libarchive поддерживает RAR4/RAR5, ZIP, 7z)
    if let Ok(output) = run_hidden_pipe("tar", &["-tf", &archive_path.to_string_lossy()]) {
        if output.status.success() {
            let listing = String::from_utf8_lossy(&output.stdout);
            let entries: Vec<String> = listing
                .lines()
                .map(str::trim)
                .filter(|line| {
                    !line.is_empty()
                        && !line.ends_with('/')
                        && !line.ends_with('\\')
                        && is_supported_image_name(line)
                })
                .map(str::to_string)
                .collect();
            if !entries.is_empty() {
                return Ok(entries);
            }
        }
    }

    // 2. Резервный путь через 7-Zip, если установлен в системе
    for sevenz_bin in candidate_7z_paths() {
        if let Ok(output) = run_hidden_pipe(
            &sevenz_bin,
            &["l", "-slt", "-sccUTF-8", &archive_path.to_string_lossy()],
        ) {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                let entries: Vec<String> = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("Path = "))
                    .map(str::trim)
                    .filter(|p| *p != archive_path.to_string_lossy() && is_supported_image_name(p))
                    .map(str::to_string)
                    .collect();
                if !entries.is_empty() {
                    return Ok(entries);
                }
            }
        }
    }

    anyhow::bail!(
        "Не удалось прочитать оглавление RAR-архива (проверьте наличие системного tar.exe или 7-Zip)"
    )
}

/// Потоковое извлечение одного файла напрямую в stdout (`Vec<u8>`) без создания файлов на диске.
fn extract_cli_single(archive_path: &Path, entry_name: &str) -> anyhow::Result<Vec<u8>> {
    let archive_str = archive_path.to_string_lossy();

    if let Ok(output) = run_hidden_pipe("tar", &["-xOf", &archive_str, entry_name]) {
        if output.status.success() && !output.stdout.is_empty() {
            return Ok(output.stdout);
        }
    }

    for sevenz_bin in candidate_7z_paths() {
        if let Ok(output) = run_hidden_pipe(&sevenz_bin, &["x", "-so", &archive_str, entry_name]) {
            if output.status.success() && !output.stdout.is_empty() {
                return Ok(output.stdout);
            }
        }
    }

    anyhow::bail!(
        "Не удалось потоково извлечь «{}» из архива в память",
        entry_name
    )
}

fn candidate_7z_paths() -> [&'static str; 3] {
    [
        "7z",
        r"C:\Program Files\7-Zip\7z.exe",
        r"C:\Program Files (x86)\7-Zip\7z.exe",
    ]
}

fn run_hidden_pipe(program: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden_command(&mut cmd);
    cmd.output()
}

#[cfg(target_os = "windows")]
fn configure_hidden_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(target_os = "windows"))]
fn configure_hidden_command(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_zip_streaming_list_and_read_in_natural_order() {
        let tmp_dir = std::env::temp_dir();
        let zip_path = tmp_dir.join("refloupe_test_pack.zip");

        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();

            writer.start_file("img_10.png", opts).unwrap();
            writer.write_all(b"PNG10").unwrap();

            writer.start_file("__MACOSX/._img_2.png", opts).unwrap();
            writer.write_all(b"JUNK").unwrap();

            writer.start_file("img_2.png", opts).unwrap();
            writer.write_all(b"PNG2").unwrap();

            writer.start_file("readme.txt", opts).unwrap();
            writer.write_all(b"TEXT").unwrap();

            writer.finish().unwrap();
        }

        let listed = list_archive_images(&zip_path).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].display_name(), "img_2.png");
        assert_eq!(listed[1].display_name(), "img_10.png");

        let bytes = read_archive_entry(&zip_path, "img_2.png").unwrap();
        assert_eq!(bytes.as_slice(), b"PNG2");

        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn test_zip_nested_subfolders_sorted_naturally() {
        let tmp_dir = std::env::temp_dir();
        let zip_path = tmp_dir.join("refloupe_nested_folders_test.zip");

        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();

            for name in [
                "chapter_10/page_1.png",
                "chapter_2/page_10.png",
                "chapter_2/page_2.png",
            ] {
                writer.start_file(name, opts).unwrap();
                writer.write_all(name.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }

        let listed = list_archive_images(&zip_path).unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].full_display_path().ends_with("chapter_2/page_2.png"), true);
        assert_eq!(listed[1].full_display_path().ends_with("chapter_2/page_10.png"), true);
        assert_eq!(listed[2].full_display_path().ends_with("chapter_10/page_1.png"), true);

        // Проверяем чтение размеров и выборочное потоковое извлечение отдельных картинок из архива
        let metas = list_archive_images_with_sizes(&zip_path).unwrap();
        assert_eq!(metas.len(), 3);
        assert!(metas.iter().all(|m| m.size_bytes > 0));

        let mut only_first = HashSet::new();
        only_first.insert(metas[0].entry.clone());
        let mut streamed_names = Vec::new();
        let streamed_cnt = stream_archive_selected_images(&zip_path, Some(&only_first), |src, _| {
            streamed_names.push(src.display_name());
            true
        })
        .unwrap();
        assert_eq!(streamed_cnt, 1);
        assert_eq!(streamed_names, vec!["page_2.png".to_string()]);

        let _ = std::fs::remove_file(&zip_path);
    }
}
