//! Запись в папку сборок на диске владельца.

use anyhow::{Context, Result, bail};
use scam_core::paths;
use scam_core::remote::Store;
use scam_core::yadisk::Resource;
use scam_core::yadisk::{Disk, public_link_id};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::path::PathBuf;
use tokio::sync::Mutex;

/// Находит путь опубликованной папки из `scam.config.json` на диске владельца токена.
pub async fn resolve_root(disk: &Disk) -> Result<String> {
    let url = &scam_core::config::project().yandex.public_url;
    let want = public_link_id(url).with_context(|| format!("странная публичная ссылка: {url}"))?;
    let dirs = disk.public_dirs().await?;
    dirs.into_iter()
        .find(|r| r.public_url.as_deref().and_then(public_link_id) == Some(want))
        .map(|r| r.path)
        .with_context(|| {
            format!(
                "на этом аккаунте нет опубликованной папки {url}. \
                 Войди в аккаунт, которому принадлежит папка, и проверь, что доступ по ссылке включён"
            )
        })
}

pub struct Publisher {
    pub disk: Disk,
    pub root: String,
    made_dirs: Mutex<HashSet<String>>,
}

impl Publisher {
    pub async fn connect(http: reqwest::Client) -> Result<Self> {
        let token = crate::auth::require_token()?;
        let disk = Disk::new(http, token);
        let root = resolve_root(&disk).await?;
        Ok(Self {
            disk,
            root,
            made_dirs: Mutex::new(HashSet::new()),
        })
    }

    pub fn store(&self) -> Store {
        Store::Private {
            disk: self.disk.clone(),
            root: self.root.clone(),
        }
    }

    pub fn path(&self, rel: &str) -> String {
        Store::private_path(&self.root, rel)
    }

    /// Создаёт папку и всех родителей (относительно корня).
    pub async fn mkdir_p(&self, rel_dir: &str) -> Result<()> {
        let mut cur = String::new();
        for part in rel_dir.split('/') {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(part);
            let mut dirs = self.made_dirs.lock().await;
            if dirs.contains(&cur) {
                continue;
            }
            self.disk.mkdir(&self.path(&cur)).await?;
            dirs.insert(cur.clone());
        }
        Ok(())
    }

    // A fresh directory listing also finds objects from interrupted publications.
    pub async fn missing_objects(
        &self,
        objects: HashMap<String, (PathBuf, u64)>,
        progress: impl Fn(u64),
    ) -> Result<Vec<Candidate>> {
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        let mut groups = HashMap::<String, Vec<Candidate>>::new();
        for (hash, (path, size)) in objects {
            groups
                .entry(paths::object_dir(&hash))
                .or_default()
                .push((hash, path, size));
        }
        let mut missing = Vec::new();
        // For a small update a single metadata request is cheaper than listing a full bucket.
        let mut existing = HashSet::new();
        if groups.len() > 1 {
            match self.disk.list_dir(&self.path(paths::OBJECTS_DIR)).await {
                Ok(entries) => {
                    existing.insert(paths::OBJECTS_DIR.to_owned());
                    for entry in entries.into_iter().filter(Resource::is_dir) {
                        existing.insert(format!("{}/{}", paths::OBJECTS_DIR, entry.name));
                    }
                    self.made_dirs.lock().await.extend(existing.iter().cloned());
                }
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(e.into()),
            }
            groups.retain(|dir, files| {
                if existing.contains(dir) {
                    return true;
                }
                progress(files.len() as u64);
                missing.append(files);
                false
            });
        }
        for (dir, mut files) in groups {
            let count = files.len() as u64;
            if files.len() == 1 {
                let (hash, _, size) = &files[0];
                let entry = self
                    .disk
                    .resource(&self.path(&paths::object_file(hash)))
                    .await?;
                if !entry.is_some_and(|r| r.kind == "file" && r.size == Some(*size)) {
                    missing.append(&mut files);
                }
            } else {
                let entries = match self.disk.list_dir(&self.path(&dir)).await {
                    Ok(entries) => entries,
                    Err(e) if e.is_not_found() => Vec::new(),
                    Err(e) => return Err(e.into()),
                };
                retain_missing(&mut files, entries);
                missing.append(&mut files);
            }
            progress(count);
        }
        Ok(missing)
    }

    pub async fn upload_object(&self, sha1: &str, file: &Path) -> Result<()> {
        use scam_core::yadisk::YaError;
        let dir = paths::object_dir(sha1);
        let path = self.path(&paths::object_file(sha1));
        self.mkdir_p(&dir).await?;
        for attempt in 0..=4 {
            match self.disk.upload_file(&path, file, true).await {
                Ok(()) => return Ok(()),
                Err(e @ YaError::Api { status: 409, .. }) => {
                    // A previous PUT may have committed even if the client missed its reply.
                    if self.verify_conflict(sha1).await.with_context(|| {
                        format!(
                            "409 при загрузке {}: проверка объекта {path}",
                            file.display()
                        )
                    })? {
                        return Ok(());
                    }
                    if attempt == 4 {
                        return Err(e).with_context(|| {
                            format!("не удалось залить {} за 5 попыток", file.display())
                        });
                    }
                    let seconds = 2u64 << attempt;
                    crate::ui::warn(format!(
                        "409: объект {sha1} пока отсутствует, повтор через {seconds} с"
                    ));
                    tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                    if attempt == 0 && self.disk.resource(&self.path(&dir)).await?.is_none() {
                        self.made_dirs.lock().await.remove(&dir);
                        self.mkdir_p(&dir).await?;
                    }
                    if self.verify_conflict(sha1).await? {
                        return Ok(());
                    }
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("не удалось залить {}", file.display()));
                }
            }
        }
        unreachable!()
    }

    async fn verify_conflict(&self, sha1: &str) -> Result<bool> {
        let path = self.path(&paths::object_file(sha1));
        let Some(entry) = self.disk.resource(&path).await? else {
            return Ok(false);
        };
        if entry.kind != "file" {
            bail!("ожидался файл, но путь занят: {path}");
        }
        match self.disk.get_bytes(&path).await {
            Ok(bytes) => verify_content(sha1, &bytes),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn put_json<T: Serialize>(
        &self,
        rel: &str,
        value: &T,
        overwrite: bool,
    ) -> Result<()> {
        let mut data = serde_json::to_vec_pretty(value)?;
        data.push(b'\n');
        if let Some((dir, _)) = rel.rsplit_once('/') {
            self.mkdir_p(dir).await?;
        }
        self.disk
            .upload_bytes(&self.path(rel), &data, overwrite)
            .await
            .with_context(|| format!("не удалось записать {rel}"))
    }

    /// Номера всех билдов сборки на диске.
    pub async fn build_numbers(&self, pack: &str) -> Result<Vec<u64>> {
        let items = match self
            .disk
            .list_dir(&self.path(&paths::builds_dir(pack)))
            .await
        {
            Ok(items) => items,
            Err(e) if e.is_not_found() => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut nums: Vec<u64> = items
            .iter()
            .filter_map(|r| r.name.strip_suffix(".json")?.parse().ok())
            .collect();
        nums.sort_unstable();
        Ok(nums)
    }

    pub async fn delete(&self, rel: &str, permanently: bool) -> Result<()> {
        if rel.is_empty() || rel.contains("..") {
            bail!("отказ удалять «{rel}»");
        }
        Ok(self.disk.delete(&self.path(rel), permanently).await?)
    }
}

type Candidate = (String, PathBuf, u64);

fn retain_missing(files: &mut Vec<Candidate>, entries: Vec<Resource>) {
    let sizes: HashMap<_, _> = entries
        .into_iter()
        .filter(|r| r.kind == "file")
        .filter_map(|r| Some((r.name, r.size?)))
        .collect();
    files.retain(|(hash, _, size)| sizes.get(hash) != Some(size));
}

fn verify_content(expected: &str, bytes: &[u8]) -> Result<bool> {
    let actual = scam_core::hash::sha1_bytes(bytes);
    if actual != expected {
        bail!("конфликт содержимого на Диске: ожидался {expected}, получен {actual}");
    }
    Ok(true)
}

#[cfg(test)]
mod inventory_tests {
    use super::*;
    #[test]
    fn conflict_checks_bytes_even_when_sizes_match() {
        let expected = scam_core::hash::sha1_bytes(b"abc");
        assert!(verify_content(&expected, b"abc").unwrap());
        assert!(verify_content(&expected, b"xyz").is_err());
    }

    #[tokio::test]
    #[ignore = "requires a configured Yandex Disk and SCAM_CHECK_OBJECT"]
    async fn check_remote_object() -> Result<()> {
        let hash = std::env::var("SCAM_CHECK_OBJECT")?;
        assert!(paths::is_sha1(&hash));
        let publisher =
            Publisher::connect(scam_core::yadisk::http_client("scam-pack/check")).await?;
        println!(
            "Object verified: {}",
            publisher.verify_conflict(&hash).await?
        );
        Ok(())
    }

    #[test]
    fn resume_only_skips_matching_files() {
        let mut files: Vec<_> = ["done", "partial", "absent", "folder", "unknown"]
            .into_iter()
            .map(|h| (h.to_string(), PathBuf::from(h), 12))
            .collect();
        let entries = serde_json::from_str(
            r#"[
            {"path":"a","name":"done","type":"file","size":12},
            {"path":"b","name":"partial","type":"file","size":1},
            {"path":"c","name":"folder","type":"dir","size":12},
            {"path":"d","name":"unknown","type":"file"}
        ]"#,
        )
        .unwrap();
        retain_missing(&mut files, entries);
        assert_eq!(
            files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(),
            ["partial", "absent", "folder", "unknown"]
        );
    }
}
