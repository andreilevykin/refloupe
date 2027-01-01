pub const CURRENT_APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub enum UpdateCheckStatus {
    UpToDate {
        current_version: String,
    },
    UpdateAvailable {
        current_version: String,
        latest_version: String,
        release_title: String,
    },
}

pub fn parse_github_repo_slug(raw: &str) -> anyhow::Result<(String, String)> {
    let trimmed = raw
        .trim()
        .trim_start_matches("https://github.com/")
        .trim_start_matches("http://github.com/")
        .trim_matches('/');

    let mut parts = trimmed.split('/');
    let owner = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Укажите репозиторий в формате owner/repo"))?;
    let repo = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Укажите репозиторий в формате owner/repo"))?;

    Ok((owner.to_string(), repo.to_string()))
}

pub fn check_github_updates_blocking(repo_slug: &str) -> anyhow::Result<UpdateCheckStatus> {
    let (owner, repo) = parse_github_repo_slug(repo_slug)?;

    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(&owner)
        .repo_name(&repo)
        .build()?
        .fetch()?;

    let Some(latest) = releases.first() else {
        return Ok(UpdateCheckStatus::UpToDate {
            current_version: CURRENT_APP_VERSION.to_string(),
        });
    };

    let latest_ver = latest.version.trim_start_matches('v').to_string();
    let is_newer = self_update::version::bump_is_greater(CURRENT_APP_VERSION, &latest_ver)
        .unwrap_or(false);

    if is_newer {
        Ok(UpdateCheckStatus::UpdateAvailable {
            current_version: CURRENT_APP_VERSION.to_string(),
            latest_version: latest_ver,
            release_title: latest.name.clone(),
        })
    } else {
        Ok(UpdateCheckStatus::UpToDate {
            current_version: CURRENT_APP_VERSION.to_string(),
        })
    }
}

pub fn install_github_update_blocking(repo_slug: &str) -> anyhow::Result<String> {
    let (owner, repo) = parse_github_repo_slug(repo_slug)?;

    let status = self_update::backends::github::Update::configure()
        .repo_owner(&owner)
        .repo_name(&repo)
        .bin_name("refloupe")
        .show_download_progress(false)
        .no_confirm(true)
        .current_version(CURRENT_APP_VERSION)
        .build()?
        .update()?;

    match status {
        self_update::Status::UpToDate(v) => Ok(format!("Установлена актуальная версия v{}", v)),
        self_update::Status::Updated(v) => Ok(format!(
            "Обновление v{} установлено — перезапустите RefLoupe",
            v
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_github_slug() {
        assert_eq!(
            parse_github_repo_slug("myuser/refloupe").unwrap(),
            ("myuser".to_string(), "refloupe".to_string())
        );
        assert_eq!(
            parse_github_repo_slug("https://github.com/studio/refloupe/").unwrap(),
            ("studio".to_string(), "refloupe".to_string())
        );
        assert!(parse_github_repo_slug("invalid_slug").is_err());
    }
}
