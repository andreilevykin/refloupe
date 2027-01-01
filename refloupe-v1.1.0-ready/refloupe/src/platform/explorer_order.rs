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

/// Собирает список изображений для открытого файла или папки, включая все вложенные подпапки.
pub fn list_directory_for_target(target: &Path) -> Option<DirectoryListing> {
    let (dir, active_file) = if target.is_dir() {
        (target.to_path_buf(), None)
    } else {
        let parent = target.parent()?.to_path_buf();
        (parent, Some(target.to_path_buf()))
    };

    let (mut files, synced_with_explorer) = match query_open_explorer_order(&dir) {
        Some(mut explorer_files) if !explorer_files.is_empty() => {
            let sub_files = read_subdirs_only_recursive_natural_sorted(&dir);
            explorer_files.extend(sub_files);
            (explorer_files, true)
        }
        _ => (read_dir_recursive_natural_sorted(&dir), false),
    };

    if let Some(ref current) = active_file {
        let norm_current = normalize_path_key(current);
        if !files.iter().any(|p| normalize_path_key(p) == norm_current)
            && current.is_file()
            && is_supported_stage1_image(current)
        {
            files.push(current.clone());
        }
    }

    if files.is_empty() {
        return None;
    }

    let current_index = active_file
        .as_ref()
        .and_then(|curr| {
            let key = normalize_path_key(curr);
            files.iter().position(|p| normalize_path_key(p) == key)
        })
        .unwrap_or(0);

    Some(DirectoryListing {
        files,
        current_index,
        synced_with_explorer,
    })
}

/// Чтение одного уровня папки с диска и сортировка в стиле Проводника Windows (`StrCmpLogicalW`).
pub fn read_dir_natural_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_file() && is_supported_stage1_image(path))
        .collect();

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

/// Нормализует путь Windows для надёжного сравнения (убирает префикс `\\?\`, слэши в конце и регистр).
pub fn normalize_path_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();

    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };

    let trimmed = if stripped.len() > 3 {
        stripped.trim_end_matches(['\\', '/']).to_string()
    } else {
        stripped
    };

    trimmed.to_lowercase()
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

        let mut ordered = Vec::with_capacity(item_count.max(0) as usize);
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
}
