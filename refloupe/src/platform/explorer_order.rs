#![allow(dead_code)]

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::io::source::is_supported_image_path;

/// Результат сканирования папки (включая вложенные подпапки) с учётом порядка Проводника Windows.
#[derive(Debug, Clone)]
pub struct DirectoryListing {
    pub files: Vec<PathBuf>,
    pub current_index: usize,
    /// `true`, если порядок корневого уровня взят напрямую из открытого окна Проводника Windows.
    pub synced_with_explorer: bool,
}

/// Проверяет, поддерживается ли файл просмотрщиком и холстом `RefLoupe`.
pub fn is_supported_stage1_image(path: &Path) -> bool {
    is_supported_image_path(path)
}

pub fn is_ignored_directory_name(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "__MACOSX" | "$RECYCLE.BIN" | "System Volume Information" | "node_modules" | "target"
        )
}

/// Максимум элементов в открытом окне Проводника Windows, при котором опрашивается медленный COM-интерфейс `IFolderView2`.
/// Для гигантских папок (> 1 500 файлов) сразу используется сверхбыстрый прямой обход диска (`read_dir`).
const MAX_EXPLORER_COM_ITEMS: i32 = 1_500;

/// Собирает список изображений для открытого файла или папки:
/// - для одиночного файла быстро читает ТОЛЬКО его текущую папку (без обхода вложенных подпапок на десятки ГБ)
///   и ищет индекс за O(N) по имени/лексическому ключу без единого `std::fs::canonicalize` на файл;
/// - для явно открытой папки обходит её рекурсивно вместе со всеми подпапками.
pub fn list_directory_for_target(target: &Path) -> Option<DirectoryListing> {
    let is_folder_target = target.is_dir();
    let (dir, active_file) = if is_folder_target {
        (target.to_path_buf(), None)
    } else {
        let parent = target.parent()?.to_path_buf();
        (parent, Some(target.to_path_buf()))
    };

    let (mut files, synced_with_explorer) = if is_folder_target {
        match query_open_explorer_order(&dir) {
            Some(mut explorer_files) if !explorer_files.is_empty() => {
                let sub_files = read_subdirs_only_recursive_natural_sorted(&dir);
                explorer_files.extend(sub_files);
                (explorer_files, true)
            }
            _ => (read_dir_recursive_natural_sorted(&dir), false),
        }
    } else {
        match query_open_explorer_order(&dir) {
            Some(explorer_files) if !explorer_files.is_empty() => (explorer_files, true),
            _ => (read_dir_natural_sorted(&dir), false),
        }
    };

    let mut current_index = 0usize;
    if let Some(ref current) = active_file {
        if let Some(idx) = find_file_index_fast(&files, current) {
            current_index = idx;
        } else if current.is_file() && is_supported_stage1_image(current) {
            current_index = files.len();
            files.push(current.clone());
        }
    }

    if files.is_empty() {
        return None;
    }

    Some(DirectoryListing {
        files,
        current_index,
        synced_with_explorer,
    })
}

/// Быстрый поиск открытого файла в списке папки без `std::fs::canonicalize` на каждый элемент.
fn find_file_index_fast(files: &[PathBuf], current: &Path) -> Option<usize> {
    let target_lex = normalize_path_key_lexical(current);
    if let Some(idx) = files
        .iter()
        .position(|p| normalize_path_key_lexical(p) == target_lex)
    {
        return Some(idx);
    }

    // Резервное сопоставление по имени файла (когда Проводник вернул путь в другом регистре/формате диска)
    let target_name = current.file_name().and_then(|s| s.to_str())?.to_lowercase();
    files.iter().position(|p| {
        p.file_name()
            .and_then(|s| s.to_str())
            .map(|n| n.to_lowercase() == target_name)
            .unwrap_or(false)
    })
}

/// Чтение одного уровня папки с диска и сортировка в стиле Проводника Windows (`StrCmpLogicalW`).
/// Использует `DirEntry::file_type()` (на Windows приходит сразу из `FindNextFileW` без лишних системных вызовов).
pub fn read_dir_natural_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_supported_stage1_image(&path) {
            continue;
        }
        let is_file = match entry.file_type() {
            Ok(ft) if ft.is_file() => true,
            Ok(ft) if ft.is_symlink() => path.is_file(),
            _ => false,
        };
        if is_file {
            files.push(path);
        }
    }

    files.sort_by(|a, b| {
        let name_a = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let name_b = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_filename_cmp(name_a, name_b)
    });

    files
}

/// Рекурсивно обходит папку и все её вложенные подпапки в естественном порядке Проводника:
/// на каждом уровне сначала идут файлы текущей папки, затем по порядку раскрываются подкаталоги.
pub fn read_dir_recursive_natural_sorted(root_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_dir_recursive_inner(root_dir, true, &mut out);
    out
}

fn read_subdirs_only_recursive_natural_sorted(root_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_dir_recursive_inner(root_dir, false, &mut out);
    out
}

fn collect_dir_recursive_inner(dir: &Path, include_root_files: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut files = Vec::new();
    let mut subdirs = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            if include_root_files && path.is_file() && is_supported_stage1_image(&path) {
                files.push(path);
            }
            continue;
        }
        if ft.is_dir() {
            let dir_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !is_ignored_directory_name(dir_name) {
                subdirs.push(path);
            }
        } else if include_root_files && ft.is_file() && is_supported_stage1_image(&path) {
            files.push(path);
        }
    }

    let by_name = |a: &PathBuf, b: &PathBuf| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_filename_cmp(na, nb)
    };
    files.sort_by(by_name);
    subdirs.sort_by(by_name);

    out.extend(files);
    for sub in subdirs {
        collect_dir_recursive_inner(&sub, true, out);
    }
}

/// Посегментное естественное сравнение относительных путей (для вложенных папок на диске и в архивах).
pub fn natural_relative_path_cmp(a: &str, b: &str) -> Ordering {
    let mut segs_a = a.split(['/', '\\']).filter(|s| !s.is_empty());
    let mut segs_b = b.split(['/', '\\']).filter(|s| !s.is_empty());

    loop {
        match (segs_a.next(), segs_b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(sa), Some(sb)) => match natural_filename_cmp(sa, sb) {
                Ordering::Equal => continue,
                non_eq => return non_eq,
            },
        }
    }
}

/// Естественное сравнение имён файлов, эквивалентное логике `StrCmpLogicalW`.
pub fn natural_filename_cmp(a: &str, b: &str) -> Ordering {
    let mut chars_a = a.chars().peekable();
    let mut chars_b = b.chars().peekable();

    loop {
        match (chars_a.peek(), chars_b.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut zeros_a = 0usize;
                while chars_a.peek() == Some(&'0') {
                    chars_a.next();
                    zeros_a += 1;
                }
                let mut digits_a = String::new();
                while let Some(&d) = chars_a.peek() {
                    if d.is_ascii_digit() {
                        digits_a.push(d);
                        chars_a.next();
                    } else {
                        break;
                    }
                }

                let mut zeros_b = 0usize;
                while chars_b.peek() == Some(&'0') {
                    chars_b.next();
                    zeros_b += 1;
                }
                let mut digits_b = String::new();
                while let Some(&d) = chars_b.peek() {
                    if d.is_ascii_digit() {
                        digits_b.push(d);
                        chars_b.next();
                    } else {
                        break;
                    }
                }

                match digits_a.len().cmp(&digits_b.len()) {
                    Ordering::Equal => match digits_a.cmp(&digits_b) {
                        Ordering::Equal => match zeros_a.cmp(&zeros_b) {
                            Ordering::Equal => continue,
                            non_eq => return non_eq.reverse(),
                        },
                        non_eq => return non_eq,
                    },
                    non_eq => return non_eq,
                }
            }
            _ => {
                let ca = chars_a.next().unwrap();
                let cb = chars_b.next().unwrap();
                let la = ca.to_lowercase().next().unwrap_or(ca);
                let lb = cb.to_lowercase().next().unwrap_or(cb);
                match la.cmp(&lb) {
                    Ordering::Equal => continue,
                    non_eq => return non_eq,
                }
            }
        }
    }
}

/// Мгновенная лексическая нормализация пути без обращений к диску (`0` системных вызовов).
pub fn normalize_path_key_lexical(path: &Path) -> String {
    let raw = path.to_string_lossy();

    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };

    let unified = stripped.replace('/', "\\");
    let trimmed = if unified.len() > 3 {
        unified.trim_end_matches('\\').to_string()
    } else {
        unified
    };

    trimmed.to_lowercase()
}

/// Нормализует путь Windows для надёжного сравнения (убирает префикс `\\?\`, слэши в конце и регистр).
pub fn normalize_path_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path_key_lexical(&resolved)
}

#[cfg(target_os = "windows")]
fn query_open_explorer_order(target_dir: &Path) -> Option<Vec<PathBuf>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::{Interface, PWSTR, VARIANT};
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IServiceProvider,
        CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        IFolderView2, IPersistFolder2, IShellBrowser, IShellItem, IShellWindows,
        SHCreateItemFromIDList, SID_STopLevelBrowser, SIGDN_FILESYSPATH, SVGIO_ALLVIEW,
        ShellWindows,
    };

    struct ComGuard {
        should_uninit: bool,
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    unsafe fn pwstr_to_pathbuf(ptr: PWSTR) -> Option<PathBuf> {
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.0.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr.0, len);
        let os_str = OsString::from_wide(slice);
        CoTaskMemFree(Some(ptr.0 as *const core::ffi::c_void));
        Some(PathBuf::from(os_str))
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        return None;
    }
    let _guard = ComGuard {
        should_uninit: hr.is_ok(),
    };

    let shell_windows: IShellWindows =
        unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }.ok()?;
    let win_count = unsafe { shell_windows.Count() }.ok()?;
    let target_key = normalize_path_key(target_dir);

    for i in 0..win_count {
        let index = VARIANT::from(i);
        let Ok(disp) = (unsafe { shell_windows.Item(&index) }) else {
            continue;
        };
        let Ok(service_provider) = disp.cast::<IServiceProvider>() else {
            continue;
        };
        let Ok(shell_browser) =
            (unsafe { service_provider.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) })
        else {
            continue;
        };
        let Ok(shell_view) = (unsafe { shell_browser.QueryActiveShellView() }) else {
            continue;
        };
        let Ok(folder_view) = shell_view.cast::<IFolderView2>() else {
            continue;
        };

        let folder_path = unsafe {
            let Ok(persist) = folder_view.GetFolder::<IPersistFolder2>() else {
                continue;
            };
            let Ok(pidl) = persist.GetCurFolder() else {
                continue;
            };
            let item_res = SHCreateItemFromIDList::<IShellItem>(pidl as *const _);
            CoTaskMemFree(Some(pidl as *const core::ffi::c_void));
            let Ok(folder_item) = item_res else {
                continue;
            };
            let Ok(pwstr) = folder_item.GetDisplayName(SIGDN_FILESYSPATH) else {
                continue;
            };
            pwstr_to_pathbuf(pwstr)
        };

        let Some(open_dir) = folder_path else {
            continue;
        };
        if normalize_path_key(&open_dir) != target_key {
            continue;
        }

        let Ok(item_count) = (unsafe { folder_view.ItemCount(SVGIO_ALLVIEW) }) else {
            continue;
        };
        if item_count <= 0 || item_count > MAX_EXPLORER_COM_ITEMS {
            return None;
        }

        let mut ordered = Vec::with_capacity(item_count as usize);
        for idx in 0..item_count {
            let Ok(shell_item) = (unsafe { folder_view.GetItem::<IShellItem>(idx) }) else {
                continue;
            };
            let Ok(pwstr) = (unsafe { shell_item.GetDisplayName(SIGDN_FILESYSPATH) }) else {
                continue;
            };
            if let Some(item_path) = unsafe { pwstr_to_pathbuf(pwstr) } {
                if is_supported_stage1_image(&item_path) && item_path.is_file() {
                    ordered.push(item_path);
                }
            }
        }

        if !ordered.is_empty() {
            return Some(ordered);
        }
    }

    None
}

#[cfg(not(target_os = "windows"))]
fn query_open_explorer_order(_target_dir: &Path) -> Option<Vec<PathBuf>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_supported_extensions() {
        assert!(is_supported_stage1_image(Path::new("cat.JPG")));
        assert!(is_supported_stage1_image(Path::new("anim.webp")));
        assert!(is_supported_stage1_image(Path::new("photo.CR3")));
        assert!(is_supported_stage1_image(Path::new("art.psd")));
        assert!(is_supported_stage1_image(Path::new("vector.svg")));
        assert!(!is_supported_stage1_image(Path::new("notes.txt")));
        assert!(!is_supported_stage1_image(Path::new("archive.zip")));
    }

    #[test]
    fn test_natural_filename_and_nested_subfolder_sorting() {
        let mut names = vec![
            "pack_10/shot_2.png",
            "pack_2/shot_10.png",
            "pack_2/shot_2.png",
            "root_1.png",
        ];
        names.sort_by(|a, b| natural_relative_path_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "pack_2/shot_2.png",
                "pack_2/shot_10.png",
                "pack_10/shot_2.png",
                "root_1.png",
            ]
        );
    }

    #[test]
    fn test_recursive_subfolder_traversal() {
        let base = std::env::temp_dir().join("refloupe_recursive_dir_test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub_2")).unwrap();
        std::fs::create_dir_all(base.join("sub_10").join("deep")).unwrap();
        std::fs::create_dir_all(base.join(".git")).unwrap();

        std::fs::write(base.join("cover.png"), b"1").unwrap();
        std::fs::write(base.join("sub_2").join("a.jpg"), b"2").unwrap();
        std::fs::write(base.join("sub_10").join("deep").join("b.webp"), b"3").unwrap();
        std::fs::write(base.join(".git").join("hidden.png"), b"4").unwrap();

        let found = read_dir_recursive_natural_sorted(&base);
        assert_eq!(found.len(), 3);
        assert!(found[0].ends_with("cover.png"));
        assert!(found[1].ends_with("a.jpg"));
        assert!(found[2].ends_with("b.webp"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_single_file_listing_skips_nested_subfolders_and_finds_index_fast() {
        let base = std::env::temp_dir().join(format!(
            "refloupe_fast_viewer_dir_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("heavy_sub")).unwrap();

        let p1 = base.join("img_1.jpg");
        let p2 = base.join("img_2.jpg");
        let p10 = base.join("img_10.jpg");
        std::fs::write(&p1, b"a").unwrap();
        std::fs::write(&p2, b"b").unwrap();
        std::fs::write(&p10, b"c").unwrap();
        std::fs::write(base.join("heavy_sub").join("nested.jpg"), b"d").unwrap();

        // Открытие одиночного файла быстро берёт только текущую папку без глубокой рекурсии
        let single = list_directory_for_target(&p2).unwrap();
        assert_eq!(single.files.len(), 3);
        assert_eq!(single.current_index, 1);
        assert!(single.files[2].ends_with("img_10.jpg"));

        // Явное открытие папки по-прежнему включает подпапки
        let folder = list_directory_for_target(&base).unwrap();
        assert_eq!(folder.files.len(), 4);

        let _ = std::fs::remove_dir_all(&base);
    }
}
