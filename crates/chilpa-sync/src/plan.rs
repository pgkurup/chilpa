mod source_cache;

use crate::{component, conflict, invalid, model::{fingerprint, hash_text, Source}, state::{Managed, Operation},
    transport::Transport, Cancellation, Input, Playlist, RelativePath, Result, State, Target,
    AssetKind, MAX_ASSETS, MAX_METADATA_BYTES, SPACE_RESERVE};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const PLAYLIST_PART_SIZE: usize = 500;

#[derive(Clone, Copy, Debug, Default)]
pub struct ReviewOptions {
    pub remove_unselected: bool,
    pub absolute_playlist_paths: bool,
    pub flat_music: bool,
    pub split_playlists: bool,
    pub conversion: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct ActionInfo { pub key: String, pub kind: AssetKind, pub title: String, pub artist: String, pub album: String }
impl ActionInfo {
    fn of(record: &Managed, path: &RelativePath) -> Self {
        Self { key:record.key.clone(),kind:record.kind,
            title:if record.title.is_empty() { path.filename().to_owned() } else { record.title.clone() },
            artist:record.artist.clone(),album:record.album.clone() }
    }
}
#[derive(Clone, Debug)]
pub enum Action {
    Copy { path: RelativePath, bytes: u64, replaces: bool, info: ActionInfo },
    Remove { path: RelativePath, bytes: u64, info: ActionInfo },
}
/// I keep executable operations private; the UI can inspect but cannot edit an approved plan.
pub struct Plan {
    pub(crate) id: String,
    pub(crate) target: Target,
    pub(crate) revision: u64,
    pub(crate) operations: Vec<Operation>,
    actions: Vec<Action>,
    required_bytes: u64,
    unchanged: usize,
    duplicate_tracks: usize,
    source_bytes_hashed: u64,
    metadata_review: bool,
    deferred_conversion: Option<&'static str>,
    pub(crate) source_guards: Vec<Source>,
}
impl Plan {
    pub fn id(&self) -> &str { &self.id }
    pub fn target(&self) -> &Target { &self.target }
    pub fn actions(&self) -> &[Action] { &self.actions }
    pub fn required_bytes(&self) -> u64 { self.required_bytes }
    pub fn unchanged_files(&self) -> usize { self.unchanged }
    pub fn duplicate_tracks(&self) -> usize { self.duplicate_tracks }
    /// Present files in a metadata review have not been cryptographically verified.
    pub fn is_metadata_review(&self) -> bool { self.metadata_review }
    pub fn source_bytes_hashed(&self) -> u64 { self.source_bytes_hashed }
    pub fn deletion_count(&self) -> usize { self.operations.iter().filter(|op| op.desired.is_none()).count() }
    pub fn needs_conversion(&self) -> bool { self.deferred_conversion.is_some() }

    pub fn conversion_sources(&self) -> impl Iterator<Item = (&str, &Path)> + '_ {
        self.operations.iter().filter_map(|operation| {
            self.deferred_conversion?;
            let record = operation.desired.as_ref().filter(|r| r.kind == AssetKind::Media)?;
            let Source::CheckedFile { path, .. } = operation.source.as_ref()? else { return None };
            Some((record.key.as_str(), path.as_path()))
        })
    }

    /// Attach actual encoded files to the reviewed operations without changing any destination.
    pub fn materialize_conversion(&mut self, mut outputs: BTreeMap<String, PathBuf>, cancel: &Cancellation) -> Result<()> {
        let extension = self.deferred_conversion.ok_or_else(|| invalid("this sync plan has no deferred conversion"))?;
        let mut required = SPACE_RESERVE;
        for operation in &mut self.operations {
            cancel.check()?;
            let Some(record) = operation.desired.as_mut() else { continue };
            if record.kind == AssetKind::Media {
                let path = outputs.remove(&record.key).ok_or_else(|| invalid("a reviewed conversion output is missing"))?;
                let (output, digest) = encoded_source(path, extension, cancel)?;
                record.fingerprint = Some(digest);
                let original = operation.source.replace(output).ok_or_else(|| invalid("a reviewed conversion source is missing"))?;
                original.check()?;
                self.source_guards.push(original);
            }
            required = required.checked_add(record.size()).ok_or_else(|| invalid("sync size overflow"))?;
        }
        if !outputs.is_empty() { return Err(invalid("unexpected conversion outputs")); }
        for (action, operation) in self.actions.iter_mut().zip(&self.operations) {
            if let (Action::Copy { bytes, .. }, Some(record)) = (action, &operation.desired) { *bytes = record.size(); }
        }
        self.required_bytes = required;
        self.deferred_conversion = None;
        Ok(())
    }

    pub(crate) fn conversion_extension(&self) -> Option<&'static str> { self.deferred_conversion }
}

pub(crate) fn encoded_source(path: PathBuf, extension: &str, cancel: &Cancellation) -> Result<(Source, crate::Fingerprint)> {
    let path = path.canonicalize()?;
    if path.extension().and_then(|value| value.to_str()) != Some(extension) {
        return Err(invalid("a conversion output does not match the reviewed format"));
    }
    let stamp = crate::source::Stamp::read(&path)?;
    let output = Source::CheckedFile { path, stamp };
    let mut reader = output.reader()?;
    let digest = fingerprint(&mut reader, cancel)?;
    reader.check()?;
    drop(reader);
    Ok((output, digest))
}

/// I resolve the whole selection before suggesting any deletion. A missing file or playlist
/// member fails the plan, rather than silently becoming an empty desired collection.
pub fn prepare(state: &State, transport: &mut dyn Transport, inputs: &[Input], playlists: &[Playlist],
    remove_unselected: bool, cancel: &Cancellation) -> Result<Plan> {
    prepare_inner(state, transport, inputs, playlists, ReviewOptions { remove_unselected, ..Default::default() }, cancel, false, &mut |_| ())
}

/// I inspect destination metadata for a fast preview. Presence is not integrity verification.
/// Synchronization rechecks ownership and size; copied-byte verification is optional.
pub fn prepare_review(state: &State, transport: &mut dyn Transport, inputs: &[Input], playlists: &[Playlist],
    remove_unselected: bool, cancel: &Cancellation) -> Result<Plan> {
    prepare_review_with_progress(state, transport, inputs, playlists, remove_unselected, cancel, &mut |_| ())
}

pub fn prepare_review_with_progress(state: &State, transport: &mut dyn Transport, inputs: &[Input], playlists: &[Playlist],
    remove_unselected: bool, cancel: &Cancellation, progress: &mut (dyn FnMut(crate::ReviewProgress) + Send)) -> Result<Plan> {
    prepare_review_with_progress_and_absolute_paths(state, transport, inputs, playlists, remove_unselected, false, cancel, progress)
}

pub fn prepare_review_with_progress_and_absolute_paths(state: &State, transport: &mut dyn Transport,
    inputs: &[Input], playlists: &[Playlist], remove_unselected: bool, absolute_playlist_paths: bool,
    cancel: &Cancellation, progress: &mut (dyn FnMut(crate::ReviewProgress) + Send)) -> Result<Plan> {
    prepare_review_with_options(state, transport, inputs, playlists,
        ReviewOptions { remove_unselected, absolute_playlist_paths, ..Default::default() }, cancel, progress)
}

pub fn prepare_conversion_review(state: &State, transport: &mut dyn Transport,
    inputs: &[Input], playlists: &[Playlist], remove_unselected: bool, absolute_playlist_paths: bool,
    extension: &'static str, cancel: &Cancellation, progress: &mut (dyn FnMut(crate::ReviewProgress) + Send)) -> Result<Plan> {
    prepare_review_with_options(state, transport, inputs, playlists,
        ReviewOptions { remove_unselected, absolute_playlist_paths, conversion: Some(extension), ..Default::default() }, cancel, progress)
}

pub fn prepare_review_with_options(state: &State, transport: &mut dyn Transport, inputs: &[Input], playlists: &[Playlist],
    options: ReviewOptions, cancel: &Cancellation,
    progress: &mut (dyn FnMut(crate::ReviewProgress) + Send)) -> Result<Plan> {
    if options.conversion.is_some_and(|extension| !matches!(extension, "mp3" | "m4a")) {
        return Err(invalid("unsupported sync conversion format"));
    }
    transport.set_cancellation(cancel);
    // The review snapshot is scoped to this call and never reaches execution or recovery.
    transport.begin_review();
    let result = prepare_inner(state, transport, inputs, playlists, options, cancel, true, progress);
    transport.end_review();
    result
}

fn prepare_inner(state: &State, transport: &mut dyn Transport, inputs: &[Input], playlists: &[Playlist],
    options: ReviewOptions, cancel: &Cancellation, metadata_review: bool,
    progress: &mut (dyn FnMut(crate::ReviewProgress) + Send)) -> Result<Plan> {
    let ReviewOptions { remove_unselected, absolute_playlist_paths, flat_music, split_playlists, conversion } = options;
    transport.set_cancellation(cancel);
    cancel.check()?;
    if state.interrupted()? { return Err(conflict("recover the interrupted sync before planning")); }
    let target = state.target()?.ok_or_else(|| invalid("pair a storage before planning"))?;
    crate::engine::check_target(transport, &target, cancel)?;
    if inputs.len().saturating_add(playlists.len()) > MAX_ASSETS { return Err(invalid("too many selected sync assets")); }
    let mut source_cache = source_cache::Cache::load(state)?;
    let known = state.files()?;
    let mut known_by_name = BTreeMap::<String, Vec<&RelativePath>>::new();
    for (path, record) in &known {
        if record.kind == AssetKind::Media {
            known_by_name.entry(path.as_str().to_lowercase()).or_default().push(path);
        }
    }
    let mut source_guards = Vec::new();
    let mut desired = BTreeMap::<RelativePath, (Managed, Source)>::new();
    let mut tracks = BTreeMap::<&str, String>::new();
    let mut winners = BTreeMap::new();
    let mut duplicate_tracks = 0;
    let mut metadata_bytes = 0usize;
    let mut selected_bytes = 0u64;
    for (index, input) in inputs.iter().enumerate() {
        progress(crate::ReviewProgress { stage:"sources", completed:index, total:inputs.len(), current_path:input.source.display().to_string(), selected_bytes });
        cancel.check()?;
        if input.id.is_empty() || input.id.len() > 4096 || tracks.contains_key(input.id.as_str()) {
            return Err(invalid("sync track identities must be unique and nonempty"));
        }
        metadata_bytes = metadata_bytes.saturating_add(input.id.len() + input.source.as_os_str().len()
            + input.artist.len() + input.album.len() + input.title.len()
            + input.date.as_ref().map_or(0, String::len) + input.genre.as_ref().map_or(0, String::len) + 512);
        if metadata_bytes > MAX_METADATA_BYTES { return Err(invalid("sync selection exceeds its metadata budget")); }
        let source = input.source.canonicalize()?;
        if !source.is_file() { return Err(invalid("selected sync source is not a regular file")); }
        let stamp = crate::source::Stamp::read(&source)?;
        selected_bytes = selected_bytes.checked_add(stamp.size).ok_or_else(|| invalid("sync size overflow"))?;
        let extension = match conversion {
            Some(extension) => Some(extension),
            None => input.source.extension().and_then(|s| s.to_str()),
        }.filter(|s| !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .ok_or_else(|| invalid("selected media needs a portable file extension"))?.to_ascii_lowercase();
        let filename = crate::paths::media_filename(&input.title, &extension);
        let generated = if flat_music {
            RelativePath::new(format!("Music/{filename}"))?
        } else {
            let album_folder = input.album.trim_end().strip_suffix(" (Original Motion Picture Soundtrack)")
                .unwrap_or(&input.album);
            RelativePath::new(format!("Music/{}/{}/{filename}", component(&input.artist), component(album_folder)))?
        };
        let name = generated.as_str().to_lowercase();
        // Keep the spelling of an already managed path when only its case differs.
        // This lets the journal replace one path on both case-sensitive and insensitive storage.
        let path = match known_by_name.get(&name).map(Vec::as_slice) {
            Some([path]) => (**path).clone(),
            Some(_) => return Err(conflict("ambiguous managed device paths differ only by case")),
            _ => generated,
        };
        // Bump the recipe version if the encoder settings or tag-writing rules change.
        let conversion_key = conversion.map(|format| {
            if extension == "m4a" {
                let tags = serde_json::json!([input.date.as_deref(), input.genre.as_deref()]);
                format!("{extension}:v2:{}:{}", input.track_number, hash_text(&tags.to_string()))
            } else {
                format!("{format}:v1:{}", input.track_number)
            }
        });
        let previous = known.get(&path).filter(|record| record.kind == AssetKind::Media && record.key == input.id
            && record.conversion_key == conversion_key && (conversion.is_none()
                || (record.title == input.title && record.artist == input.artist && record.album == input.album)));
        let legacy = if conversion.is_none() && previous.is_some_and(|record| record.source_stamp.is_none()) {
            source_cache.cached(&source)?
        } else { None };
        let previous = previous.filter(|record| record.source_stamp.as_ref() == Some(&stamp)
            || (record.source_stamp.is_none() && legacy.is_some() && record.fingerprint == legacy));
        let digest = if conversion.is_some() || (metadata_review && !input.force_hash) { previous.and_then(|record| record.fingerprint.clone()) }
            else { Some(source_cache.fingerprint(&source, cancel, false)?) };
        stamp.check(&source)?;
        let checked = Source::CheckedFile { path:source, stamp:stamp.clone() };
        tracks.insert(input.id.as_str(), name.clone());
        if let Some(earlier) = winners.insert(name, path.clone()) {
            desired.remove(&earlier);
            duplicate_tracks += 1;
        }
        desired.insert(path, (Managed { fingerprint:digest, source_stamp:Some(stamp), conversion_key, kind:AssetKind::Media, key:input.id.clone(),
            title:input.title.clone(),artist:input.artist.clone(),album:input.album.clone() }, checked));
    }
    progress(crate::ReviewProgress { stage:"sources", completed:inputs.len(), total:inputs.len(), current_path:String::new(), selected_bytes });
    let mut playlist_ids = BTreeSet::new();
    for (index, playlist) in playlists.iter().enumerate() {
        progress(crate::ReviewProgress { stage:"playlists", completed:index, total:playlists.len(), current_path:playlist.name.clone(), selected_bytes });
        cancel.check()?;
        if playlist.id.is_empty() || playlist.id.len() > 4096 || !playlist_ids.insert(&playlist.id) { return Err(invalid("sync playlist identities must be unique and nonempty")); }
        let header = b"#EXTM3U\n";
        let prefix: &[u8] = if absolute_playlist_paths { b"D:\\Chilpa\\" } else { b"../" };
        let part_size = if split_playlists { PLAYLIST_PART_SIZE } else { playlist.tracks.len().max(1) };
        let part_count = playlist.tracks.len().div_ceil(part_size).max(1);
        if desired.len().saturating_add(part_count) > MAX_ASSETS {
            return Err(invalid("too many selected sync assets"));
        }
        let mut entries = Vec::new();
        let mut entry_bytes = 0usize;
        for key in &playlist.tracks {
            cancel.check()?;
            let path = tracks.get(key.as_str()).and_then(|name| winners.get(name))
                .ok_or_else(|| invalid("a playlist member is missing from the resolved sync selection"))?;
            let size = prefix.len() + path.as_str().len() + 1;
            entry_bytes = entry_bytes.saturating_add(size);
            if !split_playlists && header.len() + entry_bytes > 1024 * 1024 {
                return Err(invalid("sync playlist exceeds 1 MiB"));
            }
            if metadata_bytes.saturating_add(entry_bytes.saturating_mul(2)) > MAX_METADATA_BYTES {
                return Err(invalid("sync selection exceeds its metadata budget"));
            }
            entries.push((path.filename().to_lowercase(), path, size));
        }
        // Sort the full playlist by device filename before dividing it into parts.
        // The full path breaks ties when different folders contain the same filename.
        entries.sort_unstable();
        let id = hash_text(&playlist.id);
        let name = component(&playlist.name);
        // An empty playlist still produces its existing header-only file.
        for part in 0..part_count {
            cancel.check()?;
            let start = part * part_size;
            let end = start.saturating_add(part_size).min(entries.len());
            let part_entries = &entries[start..end];
            let size = header.len() + part_entries.iter().map(|(_, _, size)| *size).sum::<usize>();
            if size > 1024 * 1024 { return Err(invalid("sync playlist exceeds 1 MiB")); }
            let mut bytes = Vec::with_capacity(size);
            bytes.extend_from_slice(header);
            for (_, path, _) in part_entries {
                cancel.check()?;
                bytes.extend_from_slice(prefix);
                if absolute_playlist_paths {
                    bytes.extend_from_slice(path.as_str().replace('/', "\\").as_bytes());
                } else {
                    bytes.extend_from_slice(path.as_str().as_bytes());
                }
                bytes.push(b'\n');
            }
            let (suffix, title) = if part == 0 { (String::new(), playlist.name.clone()) }
                else { let suffix = format!("_{}", part + 1); let title = format!("{}{suffix}", playlist.name); (suffix, title) };
            metadata_bytes = metadata_bytes.saturating_add(bytes.len() * 2 + playlist.id.len() + title.len() + 512);
            if metadata_bytes > MAX_METADATA_BYTES { return Err(invalid("sync selection exceeds its metadata budget")); }
            let path = RelativePath::new(format!("Playlists/{name}--{}{suffix}.m3u8", &id[..16]))?;
            let digest = fingerprint(&mut bytes.as_slice(), cancel)?;
            if desired.insert(path, (Managed { fingerprint:Some(digest), source_stamp:None, conversion_key:None, kind:AssetKind::Playlist, key:playlist.id.clone(),
                title,artist:String::new(),album:String::new() }, Source::Bytes(bytes))).is_some() {
                return Err(conflict("distinct playlists resolve to the same device path"));
            }
        }
    }
    // A naming change is not a request to migrate selected tracks' old copies.
    let retain_media = |path: &RelativePath, record: &Managed| record.kind == AssetKind::Media
        && (!remove_unselected || (tracks.contains_key(record.key.as_str()) && previous_media_name(path, record)));
    // Retained files still belong to this manifest when pruning is disabled.
    // I reject a batch before it can create a manifest that the next run cannot read.
    let retained = desired.iter().map(|(path, (record, _))| (path, record))
        .chain(known.iter().filter(|(path, record)| retain_media(path, record) && !desired.contains_key(*path)));
    let mut manifest_bytes = 0usize;
    for (index, (path, record)) in retained.enumerate() {
        let growth = record.digest_growth();
        let record = serde_json::to_vec(record).map_err(|e| invalid(e.to_string()))?;
        manifest_bytes = manifest_bytes.saturating_add(path.as_str().len()).saturating_add(record.len()).saturating_add(growth);
        if index >= MAX_ASSETS || manifest_bytes > MAX_METADATA_BYTES {
            return Err(invalid("sync manifest exceeds its metadata budget"));
        }
    }
    let mut operations = Vec::new();
    let mut actions = Vec::new();
    let mut required_bytes = 0u64;
    let mut unchanged = 0;
    let mut deferred_conversion = None;
    // I publish all media before any playlist can reference it, then remove obsolete owned files.
    // A missing managed top-level folder proves every selected child is absent.
    // I never enumerate unrelated music outside the paired root.
    let missing_music = metadata_review && known.is_empty() && !inputs.is_empty()
        && transport.stat(&RelativePath::new("Music")?)?.is_none();
    let missing_playlists = metadata_review && known.is_empty() && !playlists.is_empty()
        && transport.stat(&RelativePath::new("Playlists")?)?.is_none();
    let destination_total = desired.len() + known.iter().filter(|(path, r)| !desired.contains_key(*path) && !retain_media(path, r)).count();
    let mut destination_completed = 0;
    for kind in [AssetKind::Media, AssetKind::Playlist] {
        for (path, (record, source)) in desired.iter().filter(|(_, (r, _))| r.kind == kind) {
            cancel.check()?;
            progress(crate::ReviewProgress { stage:"destination", completed:destination_completed, total:destination_total, current_path:path.to_string(), selected_bytes });
            let absent_parent = (record.kind == AssetKind::Media && missing_music) || (record.kind == AssetKind::Playlist && missing_playlists);
            let actual = if absent_parent { None } else { destination(transport, path, known.get(path), metadata_review, cancel)? };
            destination_completed += 1;
            let previous = known.get(path).and_then(|r| r.fingerprint.as_ref());
            if actual.is_some() && actual.as_ref() != previous { return Err(conflict(format!("unowned or externally changed file at {path}"))); }
            // Count an on-device loser only if it wasn't already counted in this selection.
            if actual.is_some() && known.get(path).is_some_and(|old| old.key != record.key && record.kind == AssetKind::Media
                && tracks.get(old.key.as_str()) != tracks.get(record.key.as_str())) {
                duplicate_tracks += 1;
            }
            if actual.is_some() && actual == record.fingerprint && known.get(path).is_some_and(|old| old.key == record.key) {
                unchanged += 1; source_guards.push(source.clone()); continue;
            }
            let bytes = if kind == AssetKind::Media && conversion.is_some() {
                deferred_conversion = conversion;
                0
            } else { record.size() };
            required_bytes = required_bytes.checked_add(bytes).ok_or_else(|| invalid("sync size overflow"))?;
            actions.push(Action::Copy { path:path.clone(), bytes, replaces:actual.is_some(),info:ActionInfo::of(record,path) });
            operations.push(Operation { path:path.clone(), previous:actual, desired:Some(record.clone()), source:Some(source.clone()) });
        }
    }
    {
        for (path, record) in known.iter().filter(|(_, r)| r.kind == AssetKind::Playlist)
            .chain(known.iter().filter(|(_, r)| r.kind == AssetKind::Media)) {
            if desired.contains_key(path) || retain_media(path, record) { continue; }
            cancel.check()?;
            progress(crate::ReviewProgress { stage:"destination", completed:destination_completed, total:destination_total, current_path:path.to_string(), selected_bytes });
            let actual = destination(transport, path, known.get(path), metadata_review, cancel)?;
            destination_completed += 1;
            if actual.is_some() && actual.as_ref() != record.fingerprint.as_ref() { return Err(conflict(format!("externally changed file cannot be removed: {path}"))); }
            actions.push(Action::Remove { path:path.clone(), bytes:actual.as_ref().map_or(0, |f| f.size),info:ActionInfo::of(record,path) });
            operations.push(Operation { path:path.clone(), previous:actual, desired:None, source:None });
        }
    }
    if operations.len() > MAX_ASSETS { return Err(invalid("too many sync changes in one batch")); }
    if operations.iter().any(|op| op.desired.is_some()) {
        required_bytes = required_bytes.checked_add(SPACE_RESERVE).ok_or_else(|| invalid("sync size overflow"))?;
    }
    progress(crate::ReviewProgress { stage:"space", completed:destination_completed, total:destination_total, current_path:String::new(), selected_bytes });
    cancel.check()?;
    if deferred_conversion.is_none() {
        let available = transport.available_bytes()?;
        cancel.check()?;
        if !operations.is_empty() && available < required_bytes { return Err(crate::Error::Space { required:required_bytes, available }); }
    }
    if !metadata_review { source_cache.save(state)?; }
    Ok(Plan { id:crate::token(), target, revision:state.revision()?, operations, actions, required_bytes, unchanged, duplicate_tracks,
        source_bytes_hashed:source_cache.bytes_hashed, metadata_review, deferred_conversion, source_guards })
}

fn previous_media_name(path: &RelativePath, record: &Managed) -> bool {
    let filename = path.filename();
    let Some((stem, _)) = filename.rsplit_once('.') else { return false };
    let Some((label, suffix)) = stem.rsplit_once("--") else { return false };
    let Some((number, _)) = label.split_once(" - ") else { return false };
    let Some((id, version)) = suffix.split_once('-') else { return false };
    let hex_version = version.strip_prefix('m').unwrap_or(version);
    number.len() >= 2 && number.bytes().all(|b| b.is_ascii_digit())
        && version.len() == 16 && hex_version.bytes().all(|b| b.is_ascii_hexdigit())
        && id == &hash_text(&record.key)[..16]
}

fn destination(transport: &mut dyn Transport, path: &RelativePath, known: Option<&Managed>,
    metadata_review: bool, cancel: &Cancellation) -> Result<Option<crate::Fingerprint>> {
    if !metadata_review { return transport.fingerprint(path, cancel); }
    let Some(info) = transport.stat(path)? else { return Ok(None) };
    let Some(known) = known else { return Err(conflict(format!("unowned file at {path}"))); };
    if info.directory || info.size != known.size() {
        return Err(conflict(format!("externally changed file at {path}")));
    }
    // I keep the intended digest for optional copy verification, without reading media here.
    Ok(Some(known.digest()?.clone()))
}
