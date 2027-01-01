use crate::packfile::{self, InitOptions, Pack};
use crate::publisher::Publisher;
use crate::scan::{self, Scan};
use crate::ui;
use anyhow::{Context, Result, bail};
use chrono::Utc;
use console::style;
use futures::{StreamExt, TryStreamExt, stream};
use scam_core::model::{
    BuildManifest, Channel, ChannelInfo, FileEntry, Index, IndexPack, Loader, LoaderKind, Memory,
    NewsItem, ObjectRef, SCHEMA,
};
use scam_core::paths;
use scam_core::remote::Store;
use scam_core::yadisk::PublicDisk;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

const CHECK_PARALLEL: usize = 8;
const UPLOAD_PARALLEL: usize = 4;

fn public_store(http: reqwest::Client) -> Store {
    Store::Public(PublicDisk::new(
        http,
        scam_core::config::project().yandex.public_url.clone(),
    ))
}

// ---------- init ----------

pub struct InitArgs {
    pub id: Option<String>,
    pub name: Option<String>,
    pub minecraft: String,
    pub loader: LoaderKind,
    pub loader_version: Option<String>,
    pub source: String,
    pub force: bool,
}

pub fn init(config: &Path, args: InitArgs) -> Result<()> {
    if config.exists() && !args.force {
        bail!(
            "{} уже есть (--force, чтобы перезаписать)",
            config.display()
        );
    }
    let dir_name = std::env::current_dir()?
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pack")
        .to_owned();
    let id = args.id.unwrap_or_else(|| slug(&dir_name));
    if !paths::is_valid_id(&id) {
        bail!("не получилось придумать id из «{dir_name}» — укажи --id");
    }
    let text = packfile::template(&InitOptions {
        name: args.name.unwrap_or(dir_name),
        id,
        minecraft: args.minecraft,
        loader: args.loader,
        loader_version: args.loader_version,
        source: args.source,
    });
    std::fs::write(config, text)?;
    ui::ok(format!("Создан {}", config.display()));
    println!("  Проверь группы и exclude, затем: scam-pack status");
    Ok(())
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(64).collect()
}

// ---------- сбор локальной сборки ----------

struct Local {
    pack: Pack,
    scan: Scan,
    files: Vec<FileEntry>,
}

/// Что делать с файлами вне групп.
#[derive(Clone, Copy, PartialEq)]
enum Unmatched {
    /// Только показать (status).
    Report,
    /// Пропустить (publish --allow-unmatched).
    Skip,
    /// Ошибка (publish).
    Fail,
}

fn collect(config: &Path, unmatched: Unmatched) -> Result<Local> {
    let pack = Pack::load(config)?;
    ui::step(format!(
        "{} — {} {} {}, папка {}",
        style(&pack.meta.name).bold(),
        pack.meta.minecraft,
        pack.loader.title(),
        pack.meta.loader_version.as_deref().unwrap_or(""),
        pack.source.display()
    ));
    let scan = scan::scan(&pack)?;
    if !scan.unmatched.is_empty() {
        let n = scan.unmatched.len();
        let note = match unmatched {
            Unmatched::Report => " — publish откажется, пока их не распределить",
            Unmatched::Skip => " — пропускаю",
            Unmatched::Fail => "",
        };
        ui::warn(format!("Файлов вне групп: {n}{note}"));
        ui::list("?", scan.unmatched.iter().cloned(), 15);
        if unmatched == Unmatched::Fail {
            bail!("добавь их в группу или в exclude, либо запусти с --allow-unmatched");
        }
    }
    let total: u64 = scan.files.iter().map(|f| f.size).sum();
    let bar = ui::bytes_bar(total, "Хэши");
    let files = scan::hash(&pack, &scan, &bar)?;
    bar.finish_and_clear();
    Ok(Local { pack, scan, files })
}

fn print_groups(local: &Local) {
    let mut per: BTreeMap<usize, (usize, u64)> = BTreeMap::new();
    for f in &local.scan.files {
        let e = per.entry(f.group).or_default();
        e.0 += 1;
        e.1 += f.size;
    }
    for (i, g) in local.pack.groups.iter().enumerate() {
        let (n, size) = per.get(&i).copied().unwrap_or_default();
        let mode = match (g.mode, g.optional) {
            (_, true) if g.enabled_by_default => "опц. вкл".to_string(),
            (_, true) => "опц. выкл".to_string(),
            (scam_core::model::GroupMode::Sync, _) => "sync".to_string(),
            (scam_core::model::GroupMode::Once, _) => format!("once r{}", g.revision),
        };
        println!(
            "    {:<16} {:<10} {:>5} файлов {:>10}",
            g.id,
            style(mode).dim(),
            n,
            ui::size(size)
        );
    }
    // Пустые группы, у которых файлы забрала группа выше, и пустые опциональные.
    for (i, g) in local.pack.groups.iter().enumerate() {
        if per.contains_key(&i) {
            continue;
        }
        if let Some(taken) = local.scan.shadowed.get(&i) {
            let (file, winner) = &taken[0];
            let winner = &local.pack.groups[*winner].id;
            ui::warn(format!(
                "Группа «{}» пустая: её файлы (например, {file}) забрала группа «{winner}», она выше. \
                 Перемести «{}» выше «{winner}».",
                g.id, g.id
            ));
        } else if g.optional {
            let masks: Vec<&str> = g.include.0.iter().map(|p| p.as_str()).collect();
            ui::warn(format!(
                "Опциональная группа «{}» пустая: ни один файл не подошёл под {}",
                g.id,
                masks.join(", ")
            ));
        }
    }
    if local.scan.excluded > 0 {
        println!(
            "    {}",
            style(format!("исключено файлов: {}", local.scan.excluded)).dim()
        );
    }
}

// ---------- сравнение ----------

#[derive(Default)]
struct Diff {
    added: Vec<String>,
    changed: Vec<String>,
    removed: Vec<String>,
}

impl Diff {
    fn new(old: &[FileEntry], new: &[FileEntry]) -> Self {
        let old_map: HashMap<&str, &FileEntry> = old.iter().map(|f| (f.path.as_str(), f)).collect();
        let new_set: HashSet<&str> = new.iter().map(|f| f.path.as_str()).collect();
        let mut d = Diff::default();
        for f in new {
            match old_map.get(f.path.as_str()) {
                None => d.added.push(f.path.clone()),
                Some(o) if o.sha1 != f.sha1 || o.group != f.group => d.changed.push(f.path.clone()),
                _ => {}
            }
        }
        d.removed = old
            .iter()
            .filter(|f| !new_set.contains(f.path.as_str()))
            .map(|f| f.path.clone())
            .collect();
        d
    }

    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }

    fn print(&self) {
        if self.is_empty() {
            println!("    файлы не изменились");
            return;
        }
        ui::list(&style("+").green().to_string(), self.added.clone(), 20);
        ui::list(&style("~").yellow().to_string(), self.changed.clone(), 20);
        ui::list(&style("-").red().to_string(), self.removed.clone(), 20);
    }
}

/// Опубликованный билд, с которым сравниваем: текущий в целевом канале, иначе самый свежий.
async fn baseline(
    store: &Store,
    entry: Option<&IndexPack>,
    channel: Channel,
) -> Result<Option<(Channel, BuildManifest)>> {
    let Some(entry) = entry else { return Ok(None) };
    let pick = entry
        .channels
        .get(channel)
        .map(|c| (channel, c.build))
        .or_else(|| {
            [Channel::Stable, Channel::Beta]
                .into_iter()
                .filter_map(|ch| entry.channels.get(ch).map(|c| (ch, c.build)))
                .max_by_key(|(_, b)| *b)
        });
    match pick {
        Some((ch, build)) => Ok(Some((ch, store.build(&entry.id, build).await?))),
        None => Ok(None),
    }
}

fn describe(entry: &IndexPack) -> String {
    let fmt = |c: Option<&ChannelInfo>| {
        c.map(|c| format!("{} (build {})", c.version, c.build))
            .unwrap_or_else(|| "—".into())
    };
    format!(
        "релиз {}, бета {}",
        fmt(entry.channels.stable.as_ref()),
        fmt(entry.channels.beta.as_ref())
    )
}

struct Prepared {
    _dir: tempfile::TempDir,
    bundles: Vec<scam_core::model::Bundle>,
    objects: HashMap<String, (PathBuf, u64)>,
}

fn prepare(local: &Local) -> Result<Prepared> {
    use std::io::Write;
    let dir = tempfile::tempdir()?;
    let paths: HashMap<_, _> = local
        .scan
        .files
        .iter()
        .map(|f| (f.rel.as_str(), &f.abs))
        .collect();
    let mut objects = HashMap::new();
    let mut groups = BTreeMap::<_, BTreeMap<_, _>>::new();
    let mut seen = HashSet::new();
    for f in &local.files {
        let path = paths[f.path.as_str()];
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if f.size > 256 * 1024 || matches!(ext.as_str(), "jar" | "zip" | "gz" | "rar" | "7z") {
            objects.insert(f.sha1.clone(), (path.clone(), f.size));
        }
    }
    for f in &local.files {
        if !objects.contains_key(&f.sha1) && seen.insert(&f.sha1) {
            groups.entry(&f.group).or_default().insert(&f.sha1, f);
        }
    }
    let mut bundles = Vec::new();
    for group in groups.into_values() {
        let mut files = group.into_values().peekable();
        while files.peek().is_some() {
            let mut chunk = Vec::new();
            let mut total = 0;
            while let Some(f) = files.peek() {
                if chunk.len() == 1024 || total + f.size > 16 * 1024 * 1024 {
                    break;
                }
                total += f.size;
                chunk.push(files.next().unwrap());
            }
            if chunk.len() == 1 {
                let f = chunk[0];
                objects.insert(f.sha1.clone(), (paths[f.path.as_str()].clone(), f.size));
                continue;
            }
            let path = dir.path().join(format!("{}.zip", bundles.len()));
            let mut writer =
                zip::ZipWriter::new(std::io::BufWriter::new(std::fs::File::create(&path)?));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .last_modified_time(zip::DateTime::default());
            let mut members = Vec::new();
            for f in chunk {
                let bytes = std::fs::read(paths[f.path.as_str()])?;
                if bytes.len() as u64 != f.size || scam_core::hash::sha1_bytes(&bytes) != f.sha1 {
                    bail!("файл изменился при упаковке: {}", f.path);
                }
                writer.start_file(&f.sha1, opts)?;
                writer.write_all(&bytes)?;
                members.push(f.sha1.clone());
            }
            writer.finish()?.flush()?;
            let (sha1, size) = scam_core::hash::sha1_file(&path)?;
            objects.insert(sha1.clone(), (path, size));
            bundles.push(scam_core::model::Bundle {
                object: ObjectRef { sha1, size },
                members,
            });
        }
    }
    ui::step(format!(
        "ZIP: {} архивов, {} уникальных файлов внутри. Всего объектов: {}, {}",
        bundles.len(),
        bundles.iter().map(|b| b.members.len()).sum::<usize>(),
        objects.len(),
        ui::size(objects.values().map(|(_, s)| *s).sum())
    ));
    Ok(Prepared {
        _dir: dir,
        bundles,
        objects,
    })
}

// ---------- status ----------

pub async fn status(http: reqwest::Client, config: &Path, beta: bool) -> Result<()> {
    let local = collect(config, Unmatched::Report)?;
    print_groups(&local);

    let prepared = prepare(&local)?;
    let store = public_store(http);
    let index = store.index().await?;
    let entry = index.pack(&local.pack.meta.id);
    let channel = if beta { Channel::Beta } else { Channel::Stable };
    let hidden_note = if index.is_hidden(&local.pack.meta.id) {
        " (скрыта)"
    } else {
        ""
    };
    match entry {
        Some(e) => ui::step(format!("На диске{hidden_note}: {}", describe(e))),
        None => ui::step("На диске этой сборки ещё нет — будет первая публикация"),
    }
    let Some((base_ch, base)) = baseline(&store, entry, channel).await? else {
        let total: u64 = prepared.objects.values().map(|(_, s)| *s).sum();
        ui::ok(format!(
            "К загрузке не больше {} объектов, {}",
            prepared.objects.len(),
            ui::size(total)
        ));
        return Ok(());
    };
    ui::step(format!(
        "Изменения относительно {} {} (build {}):",
        base_ch, base.version, base.build
    ));
    Diff::new(&base.files, &local.files).print();

    let known: HashSet<&str> = base.stored_hashes().collect();
    let new_objects: HashMap<_, _> = prepared
        .objects
        .iter()
        .filter(|(h, _)| !known.contains(h.as_str()))
        .map(|(h, (_, s))| (h, *s))
        .collect();
    ui::ok(format!(
        "К загрузке не больше {} файлов, {} (что уже лежит на диске, заливаться не будет)",
        new_objects.len(),
        ui::size(new_objects.values().sum())
    ));
    Ok(())
}

// ---------- publish ----------

pub struct PublishArgs {
    pub beta: bool,
    pub version: Option<String>,
    pub message: Option<String>,
    pub changelog: Option<PathBuf>,
    pub force: bool,
    pub allow_unmatched: bool,
    /// Новую сборку сразу скрыть.
    pub hidden: bool,
}

pub async fn publish(http: reqwest::Client, config: &Path, args: PublishArgs) -> Result<()> {
    // Сначала вход: не считать хэши гигабайтов, чтобы потом упасть на токене.
    let publisher = Publisher::connect(http).await?;
    let local = collect(
        config,
        if args.allow_unmatched {
            Unmatched::Skip
        } else {
            Unmatched::Fail
        },
    )?;
    print_groups(&local);
    let pack = &local.pack;
    let channel = if args.beta {
        Channel::Beta
    } else {
        Channel::Stable
    };

    let changelog = match (&args.message, &args.changelog) {
        (Some(_), Some(_)) => bail!("укажи что-то одно: -m или --changelog"),
        (Some(m), None) => Some(m.clone()),
        (None, Some(p)) => Some(
            std::fs::read_to_string(p)
                .with_context(|| format!("не удалось прочитать {}", p.display()))?,
        ),
        (None, None) => None,
    };

    let store = publisher.store();
    let index = store.index().await?;
    let entry = index.pack(&pack.meta.id);

    // Манифесты текущих каналов: для сравнения и чтобы не проверять уже залитые объекты.
    let mut published: Vec<BuildManifest> = Vec::new();
    if let Some(e) = entry {
        for ch in [Channel::Stable, Channel::Beta] {
            if let Some(c) = e.channels.get(ch)
                && !published.iter().any(|m| m.build == c.build)
            {
                published.push(store.build(&e.id, c.build).await?);
            }
        }
    }
    let base = baseline(&store, entry, channel).await?;

    let groups = scan::manifest_groups(pack, &local.scan);
    let prepared = prepare(&local)?;
    let mut manifest = BuildManifest {
        schema: if prepared.bundles.is_empty() {
            SCHEMA
        } else {
            scam_core::model::BUILD_SCHEMA
        },
        bundles: prepared.bundles,
        pack: pack.meta.id.clone(),
        name: pack.meta.name.clone(),
        build: 0,
        version: args
            .version
            .clone()
            .or_else(|| base.as_ref().map(|(_, b)| b.version.clone()))
            .unwrap_or_else(|| "1.0.0".into()),
        created: Utc::now(),
        minecraft: pack.meta.minecraft.clone(),
        loader: Loader {
            kind: pack.loader,
            version: pack.meta.loader_version.clone(),
        },
        java: pack.meta.java,
        memory: Memory {
            min: pack.meta.memory_min,
            recommended: pack.meta.memory_recommended,
        },
        changelog,
        groups,
        files: local.files.clone(),
    };

    scam_core::remote::validate_manifest(&manifest).map_err(anyhow::Error::msg)?;
    if let Some((base_ch, base)) = &base {
        ui::step(format!(
            "Изменения относительно {} {} (build {}):",
            base_ch, base.version, base.build
        ));
        Diff::new(&base.files, &manifest.files).print();
        let same = *base_ch == channel
            && base.files == manifest.files
            && base.bundles == manifest.bundles
            && base.groups == manifest.groups
            && base.minecraft == manifest.minecraft
            && base.loader == manifest.loader
            && base.java == manifest.java
            && base.memory == manifest.memory
            && args.version.is_none();
        if same && !args.force {
            ui::ok("Изменений нет — публиковать нечего (--force, чтобы всё равно выпустить билд)");
            return Ok(());
        }
        if channel == Channel::Stable
            && let Some(b) = published
                .iter()
                .find(|m| m.files == manifest.files && m.build != base.build)
        {
            ui::warn(format!(
                "Файлы совпадают с билдом {} — возможно, нужен `scam-pack promote {} --build {}`",
                b.build, pack.meta.id, b.build
            ));
        }
    }

    // Объекты: иконка/фон + файлы, которых нет в уже опубликованных билдах.
    let mut objects = prepared.objects;
    let known: HashSet<_> = published.iter().flat_map(|m| m.stored_hashes()).collect();
    objects.retain(|h, _| !known.contains(h.as_str()));
    let mut art = |p: &Option<PathBuf>| -> Result<Option<ObjectRef>> {
        let Some(p) = p else { return Ok(None) };
        let (sha1, size) = scam_core::hash::sha1_file(p)?;
        objects.insert(sha1.clone(), (p.clone(), size));
        Ok(Some(ObjectRef { sha1, size }))
    };
    let icon = art(&pack.icon)?;
    let background = art(&pack.background)?;

    let bar = ui::count_bar(objects.len() as u64, "Проверка");
    let missing = publisher.missing_objects(objects, |n| bar.inc(n)).await?;
    bar.finish_and_clear();

    if !missing.is_empty() {
        publisher.mkdir_p(paths::OBJECTS_DIR).await?;
        let total: u64 = missing.iter().map(|m| m.2).sum();
        ui::step(format!(
            "Загрузка {} файлов, {}",
            missing.len(),
            ui::size(total)
        ));
        let bar = ui::bytes_bar(total, "Загрузка");
        stream::iter(missing)
            .map(|(sha1, path, size)| {
                let publisher = &publisher;
                let bar = &bar;
                async move {
                    publisher.upload_object(&sha1, &path).await?;
                    bar.inc(size);
                    anyhow::Ok(())
                }
            })
            .buffer_unordered(UPLOAD_PARALLEL)
            .try_collect::<()>()
            .await?;
        bar.finish_and_clear();
    } else {
        ui::step("Все файлы уже есть на диске, заливать нечего");
    }

    // Билд → индекс. Индекс пишется последним: до этого игроки видят прошлую версию.
    let existing = publisher.build_numbers(&pack.meta.id).await?;
    let channel_max = entry
        .map(|e| {
            [e.channels.stable.as_ref(), e.channels.beta.as_ref()]
                .into_iter()
                .flatten()
                .map(|c| c.build)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    manifest.build = existing.last().copied().unwrap_or(0).max(channel_max) + 1;
    scam_core::remote::validate_manifest(&manifest).map_err(anyhow::Error::msg)?;
    publisher
        .put_json(
            &paths::build_file(&manifest.pack, manifest.build),
            &manifest,
            false,
        )
        .await
        .context("билд с таким номером уже есть — возможно, публикация шла параллельно; повтори")?;

    let mut index = store.index().await?;
    let info = ChannelInfo {
        build: manifest.build,
        version: manifest.version.clone(),
    };
    let now = Utc::now();
    match index.pack_mut(&pack.meta.id) {
        Some(e) => {
            e.name = pack.meta.name.clone();
            e.description = pack.meta.description.clone();
            e.minecraft = pack.meta.minecraft.clone();
            e.loader = pack.loader;
            e.icon = icon;
            e.background = background;
            e.server = pack.meta.server.clone();
            e.channels.set(channel, info);
            e.updated = now;
        }
        None => {
            let mut e = IndexPack {
                id: pack.meta.id.clone(),
                name: pack.meta.name.clone(),
                description: pack.meta.description.clone(),
                minecraft: pack.meta.minecraft.clone(),
                loader: pack.loader,
                icon,
                background,
                server: pack.meta.server.clone(),
                channels: Default::default(),
                updated: now,
            };
            e.channels.set(channel, info);
            if args.hidden {
                index.hidden.push(e);
            } else {
                index.packs.push(e);
            }
        }
    }
    let hidden = index.is_hidden(&pack.meta.id);
    write_index(&publisher, &mut index).await?;

    ui::ok(format!(
        "Опубликовано: {} {} (build {}) → {}",
        style(&manifest.name).bold(),
        manifest.version,
        manifest.build,
        channel
    ));
    if hidden {
        ui::warn(format!(
            "Сборка скрыта — игроки её не видят. Показать: scam-pack show {}",
            pack.meta.id
        ));
    }
    Ok(())
}

async fn write_index(publisher: &Publisher, index: &mut Index) -> Result<()> {
    index.schema = SCHEMA;
    publisher.put_json(paths::INDEX_FILE, index, true).await
}

// ---------- promote ----------

pub async fn promote(http: reqwest::Client, pack_id: &str, build: Option<u64>) -> Result<()> {
    let publisher = Publisher::connect(http).await?;
    let store = publisher.store();
    let mut index = store.index().await?;
    let entry = index
        .pack(pack_id)
        .with_context(|| format!("сборки «{pack_id}» нет на диске"))?;
    let target = match build {
        Some(b) => b,
        None => {
            entry
                .channels
                .beta
                .as_ref()
                .context("у сборки нет беты — укажи --build N")?
                .build
        }
    };
    let manifest = store.build(pack_id, target).await?;
    let old = entry.channels.stable.clone();
    if old.as_ref().is_some_and(|o| o.build == target) {
        ui::ok(format!("Билд {target} уже релиз"));
        return Ok(());
    }

    let e = index.pack_mut(pack_id).unwrap();
    e.channels.stable = Some(ChannelInfo {
        build: target,
        version: manifest.version.clone(),
    });
    e.updated = Utc::now();
    write_index(&publisher, &mut index).await?;

    let was = old
        .map(|o| format!("{} (build {})", o.version, o.build))
        .unwrap_or_else(|| "—".into());
    ui::ok(format!(
        "Релиз {pack_id}: {was} → {} (build {target})",
        manifest.version
    ));
    Ok(())
}

// ---------- list ----------

pub async fn list(http: reqwest::Client) -> Result<()> {
    let store = public_store(http);
    let index = store.index().await?;
    if index.all_packs().next().is_none() {
        ui::step("На диске пока нет сборок");
    }
    for p in index.all_packs() {
        let hidden = if index.is_hidden(&p.id) {
            style(" [скрыта]").yellow().to_string()
        } else {
            String::new()
        };
        println!(
            "{}{hidden} {} — {} {}",
            style(&p.id).bold(),
            style(format!("«{}»", p.name)).dim(),
            p.minecraft,
            p.loader.title()
        );
        println!("    {}", describe(p));
        println!(
            "    {}",
            style(format!(
                "обновлено {}",
                p.updated.format("%Y-%m-%d %H:%M UTC")
            ))
            .dim()
        );
    }
    let news = store.news().await?;
    if !news.items.is_empty() {
        ui::step(format!("Новостей: {}", news.items.len()));
    }
    Ok(())
}

// ---------- news ----------

pub async fn news_add(
    http: reqwest::Client,
    title: String,
    text: String,
    pack: Option<String>,
) -> Result<()> {
    let publisher = Publisher::connect(http).await?;
    let store = publisher.store();
    if let Some(p) = &pack
        && store.index().await?.pack(p).is_none()
    {
        bail!("сборки «{p}» нет на диске");
    }
    let mut news = store.news().await?;
    let now = Utc::now();
    let mut id = now.format("%Y%m%d-%H%M%S").to_string();
    while news.items.iter().any(|n| n.id == id) {
        id.push('x');
    }
    news.items.insert(
        0,
        NewsItem {
            id: id.clone(),
            date: now,
            title,
            text,
            pack,
        },
    );
    news.schema = SCHEMA;
    publisher.put_json(paths::NEWS_FILE, &news, true).await?;
    ui::ok(format!("Новость добавлена ({id})"));
    Ok(())
}

pub async fn news_list(http: reqwest::Client) -> Result<()> {
    let news = public_store(http).news().await?;
    if news.items.is_empty() {
        ui::step("Новостей нет");
    }
    for n in &news.items {
        let pack = n
            .pack
            .as_deref()
            .map(|p| format!(" [{p}]"))
            .unwrap_or_default();
        println!(
            "{} {}{} — {}",
            style(&n.id).dim(),
            n.date.format("%Y-%m-%d"),
            pack,
            style(&n.title).bold()
        );
    }
    Ok(())
}

pub async fn news_rm(http: reqwest::Client, id: &str) -> Result<()> {
    let publisher = Publisher::connect(http).await?;
    let mut news = publisher.store().news().await?;
    let before = news.items.len();
    news.items.retain(|n| n.id != id);
    if news.items.len() == before {
        bail!("новости {id} нет");
    }
    publisher.put_json(paths::NEWS_FILE, &news, true).await?;
    ui::ok(format!("Новость {id} удалена"));
    Ok(())
}

// ---------- hide / show ----------

pub async fn set_hidden(http: reqwest::Client, pack_id: &str, hidden: bool) -> Result<()> {
    let publisher = Publisher::connect(http).await?;
    let mut index = publisher.store().index().await?;
    if index.pack(pack_id).is_none() {
        bail!("сборки «{pack_id}» нет на диске (scam-pack list — список)");
    }
    if !index.set_hidden(pack_id, hidden) {
        ui::ok(if hidden {
            "Сборка уже скрыта"
        } else {
            "Сборка и так видна"
        });
        return Ok(());
    }
    write_index(&publisher, &mut index).await?;
    if hidden {
        ui::ok(format!(
            "Сборка {pack_id} скрыта. Билды и файлы на месте, публиковать в неё можно. Вернуть: scam-pack show {pack_id}"
        ));
    } else {
        ui::ok(format!("Сборка {pack_id} снова видна в лаунчере"));
    }
    Ok(())
}

// ---------- remove ----------

/// Убирает сборку: сначала из индекса (игроки перестают её видеть), потом её билды,
/// её новости и файлы, которые больше не нужны другим сборкам.
pub async fn remove(
    http: reqwest::Client,
    pack_id: &str,
    permanently: bool,
    yes: bool,
) -> Result<()> {
    let publisher = Publisher::connect(http.clone()).await?;
    let store = publisher.store();
    let mut index = store.index().await?;
    let entry = index
        .pack(pack_id)
        .with_context(|| format!("сборки «{pack_id}» нет на диске (scam-pack list — список)"))?
        .clone();
    let builds = publisher.build_numbers(pack_id).await?;
    let mut news = store.news().await?;
    let pack_news = news
        .items
        .iter()
        .filter(|n| n.pack.as_deref() == Some(pack_id))
        .count();

    ui::step(format!(
        "Сборка {} «{}»: {}",
        style(pack_id).bold(),
        entry.name,
        describe(&entry)
    ));
    ui::step(format!(
        "Будет удалено: билдов {}, новостей {}, и файлы, которые не нужны другим сборкам",
        builds.len(),
        pack_news
    ));
    if !yes {
        ui::warn("Пробный прогон. Чтобы удалить, добавь --yes");
        return Ok(());
    }

    index.remove(pack_id);
    write_index(&publisher, &mut index).await?;
    ui::ok("Сборка убрана из лаунчера");

    if pack_news > 0 {
        news.items.retain(|n| n.pack.as_deref() != Some(pack_id));
        news.schema = SCHEMA;
        publisher.put_json(paths::NEWS_FILE, &news, true).await?;
    }
    publisher
        .delete(&paths::pack_dir(pack_id), permanently)
        .await?;
    ui::ok("Билды удалены");

    ui::step("Удаляю файлы, которые больше не нужны другим сборкам");
    gc(http, None, permanently, true).await
}

// ---------- gc ----------

pub async fn gc(
    http: reqwest::Client,
    keep: Option<usize>,
    permanently: bool,
    yes: bool,
) -> Result<()> {
    let publisher = Publisher::connect(http).await?;
    let store = publisher.store();
    let index = store.index().await?;

    let mut delete_builds: Vec<String> = Vec::new();
    let mut referenced: HashSet<String> = HashSet::new();
    // Скрытые сборки тоже: их файлы нужны, когда сборку снова покажут.
    for p in index.all_packs() {
        referenced.extend(p.icon.iter().chain(&p.background).map(|o| o.sha1.clone()));
        let builds = publisher.build_numbers(&p.id).await?;
        let pinned: HashSet<u64> = [p.channels.stable.as_ref(), p.channels.beta.as_ref()]
            .into_iter()
            .flatten()
            .map(|c| c.build)
            .collect();
        let recent: HashSet<u64> = match keep {
            Some(k) => builds.iter().rev().take(k).copied().collect(),
            None => builds.iter().copied().collect(),
        };
        let bar = ui::count_bar(builds.len() as u64, &p.id);
        for b in &builds {
            if pinned.contains(b) || recent.contains(b) {
                let m = store.build(&p.id, *b).await?;
                referenced.extend(m.stored_hashes().map(str::to_owned));
            } else {
                delete_builds.push(paths::build_file(&p.id, *b));
            }
            bar.inc(1);
        }
        bar.finish_and_clear();
    }

    let mut orphans: Vec<(String, u64)> = Vec::new();
    let prefixes = match publisher
        .disk
        .list_dir(&publisher.path(paths::OBJECTS_DIR))
        .await
    {
        Ok(items) => items,
        Err(e) if e.is_not_found() => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let bar = ui::count_bar(prefixes.len() as u64, "Объекты");
    for dir in prefixes.iter().filter(|d| d.is_dir()) {
        for obj in publisher.disk.list_dir(&dir.path).await? {
            if paths::is_sha1(&obj.name) && !referenced.contains(&obj.name) {
                orphans.push((obj.name.clone(), obj.size.unwrap_or(0)));
            }
        }
        bar.inc(1);
    }
    bar.finish_and_clear();

    let freed: u64 = orphans.iter().map(|o| o.1).sum();
    ui::step(format!(
        "Старых билдов к удалению: {}, неиспользуемых файлов: {} ({})",
        delete_builds.len(),
        orphans.len(),
        ui::size(freed)
    ));
    ui::list("-", delete_builds.iter().cloned(), 10);
    if delete_builds.is_empty() && orphans.is_empty() {
        ui::ok("Чистить нечего");
        return Ok(());
    }
    if !yes {
        ui::warn("Пробный прогон. Чтобы удалить, добавь --yes");
        return Ok(());
    }

    let targets: Vec<String> = delete_builds
        .into_iter()
        .chain(orphans.into_iter().map(|(h, _)| paths::object_file(&h)))
        .collect();
    let bar = ui::count_bar(targets.len() as u64, "Удаление");
    stream::iter(targets)
        .map(|rel| {
            let publisher = &publisher;
            let bar = &bar;
            async move {
                publisher.delete(&rel, permanently).await?;
                bar.inc(1);
                anyhow::Ok(())
            }
        })
        .buffer_unordered(CHECK_PARALLEL)
        .try_collect::<()>()
        .await?;
    bar.finish_and_clear();
    let where_to = if permanently {
        "навсегда"
    } else {
        "в корзину Диска"
    };
    ui::ok(format!(
        "Удалено {where_to}, освобождено {}",
        ui::size(freed)
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use scam_core::sync::{ObjectSource, SyncOptions, sync};
    impl ObjectSource for Prepared {
        async fn fetch(
            &self,
            hash: &str,
            dest: &Path,
            on_chunk: &(dyn Fn(u64) + Sync),
        ) -> Result<String> {
            let (src, size) = &self.objects[hash];
            std::fs::copy(src, dest)?;
            on_chunk(*size);
            Ok(scam_core::hash::sha1_file(dest)?.0)
        }
    }
    #[tokio::test]
    #[ignore = "requires SCAM_TEST_PACK pointing at a local pack.toml"]
    async fn local_archive_roundtrip() -> Result<()> {
        let config = std::env::var("SCAM_TEST_PACK")?;
        let local = collect(Path::new(&config), Unmatched::Fail)?;
        let prepared = prepare(&local)?;
        let pack = &local.pack;
        let manifest = BuildManifest {
            schema: scam_core::model::BUILD_SCHEMA,
            bundles: prepared.bundles.clone(),
            pack: pack.meta.id.clone(),
            name: pack.meta.name.clone(),
            build: 1,
            version: "test".into(),
            created: Utc::now(),
            minecraft: pack.meta.minecraft.clone(),
            loader: Loader {
                kind: pack.loader,
                version: pack.meta.loader_version.clone(),
            },
            java: None,
            memory: Memory::default(),
            changelog: None,
            groups: scan::manifest_groups(pack, &local.scan),
            files: local.files.clone(),
        };
        assert_eq!(
            manifest.stored_hashes().collect::<HashSet<_>>(),
            prepared.objects.keys().map(String::as_str).collect()
        );
        let m: BuildManifest = serde_json::from_slice(&serde_json::to_vec(&manifest)?)?;
        let temp = tempfile::tempdir()?;
        let r = sync(temp.path(), &m, &prepared, &SyncOptions::default(), &|_| {}).await?;
        assert_eq!(r.downloaded, m.files.len());
        for f in &m.files {
            assert_eq!(
                scam_core::hash::sha1_file(&temp.path().join(&f.path))?,
                (f.sha1.clone(), f.size)
            );
        }
        println!(
            "Verified {} files from {} objects",
            r.downloaded,
            prepared.objects.len()
        );
        assert_eq!(
            sync(temp.path(), &m, &prepared, &SyncOptions::default(), &|_| {})
                .await?
                .downloaded,
            0
        );
        Ok(())
    }

    fn fe(path: &str, sha1: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            sha1: sha1.into(),
            size: 1,
            group: "g".into(),
            mod_ids: vec![],
        }
    }

    #[test]
    fn diff() {
        let old = [fe("a", "1"), fe("b", "2"), fe("c", "3")];
        let new = [fe("a", "1"), fe("b", "9"), fe("d", "4")];
        let d = Diff::new(&old, &new);
        assert_eq!(d.added, vec!["d"]);
        assert_eq!(d.changed, vec!["b"]);
        assert_eq!(d.removed, vec!["c"]);
        assert!(Diff::new(&old, &old).is_empty());
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My Pack 2"), "my-pack-2");
        assert_eq!(slug("Техно Pack"), "pack");
        assert_eq!(slug("__x__"), "x");
    }
}
