use crate::{conflict, invalid, state::{Operation, Pending}, transport::Transport, AssetKind, Cancellation, Plan, Progress,
    RelativePath, Result, State, Target};
use std::{collections::BTreeMap, path::{Path, PathBuf}};

const CONVERSION_BATCH_SIZE: usize = 5;

fn marker() -> RelativePath { RelativePath::new(".chilpa-sync/identity.json").unwrap() }

pub fn inspect_target(transport: &mut dyn Transport, cancel: &Cancellation) -> Result<Option<Target>> {
    let Some(info) = transport.stat(&marker())? else { return Ok(None) };
    if info.directory || info.size > 4096 { return Err(invalid("damaged sync identity")); }
    struct Bounded(Vec<u8>);
    impl std::io::Write for Bounded {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0.len().saturating_add(b.len()) > 4096 { return Err(std::io::Error::other("sync identity exceeds 4 KiB")); }
            self.0.extend_from_slice(b); Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut raw = Bounded(Vec::new());
    transport.read(&marker(), &mut raw, cancel)?;
    parse_target_identity(&raw.0).map(Some)
}

/// I validate the same bounded marker for read-only discovery and exclusive sessions.
pub fn parse_target_identity(bytes: &[u8]) -> Result<Target> {
    if bytes.len() > 4096 { return Err(invalid("sync identity exceeds 4 KiB")); }
    let target: Target = serde_json::from_slice(bytes).map_err(|_| invalid("damaged sync identity"))?;
    target.validate()?;
    Ok(target)
}

pub(crate) fn check_target(transport: &mut dyn Transport, target: &Target, cancel: &Cancellation) -> Result<()> {
    if inspect_target(transport, cancel)?.as_ref().map(|t| &t.id) != Some(&target.id) {
        return Err(conflict("the selected storage changed or disconnected"));
    }
    Ok(())
}

/// I write identity once per selected root, so ports, drive letters and MTP handles are irrelevant.
pub fn pair(state: &mut State, transport: &mut dyn Transport, name: &str, cancel: &Cancellation) -> Result<Target> {
    transport.set_cancellation(cancel);
    cancel.check()?;
    let target = if let Some(target) = inspect_target(transport, cancel)? { target } else {
        if state.target()?.is_some() { return Err(conflict("the paired storage identity is missing")); }
        if name.trim().is_empty() || name.len() > 256 { return Err(invalid("a sync storage needs a name of 1 to 256 bytes")); }
        let target = Target { version:1, id:crate::token(), name:name.trim().into() };
        let bytes = serde_json::to_vec(&target).map_err(|e| invalid(e.to_string()))?;
        transport.create_dir_all(&RelativePath::new(".chilpa-sync")?)?;
        let stage = RelativePath::new(format!(".chilpa-sync/identity-{}.tmp", crate::token()))?;
        transport.write_new(&stage, &mut bytes.as_slice(), bytes.len() as u64, cancel, &mut |_| ())?;
        let expected = crate::model::fingerprint(&mut bytes.as_slice(), cancel)?;
        if transport.fingerprint(&stage, cancel)?.as_ref() != Some(&expected) { return Err(conflict("storage identity failed verification")); }
        transport.rename_new(&stage, &marker())?;
        target
    };
    state.bind(&target)?;
    Ok(target)
}

fn discard_stage(transport: &mut dyn Transport, pending: &Pending) -> Result<()> {
    if let Some(info) = transport.stat(&pending.stage)? {
        if info.directory { return Err(conflict("a directory occupies sync staging")); }
        transport.remove_file(&pending.stage)?;
    }
    Ok(())
}

/// I reconcile the journal against bytes on the device, including the crash window between
/// a successful rename and its local database commit. I never infer success from a lost reply.
pub fn recover(state: &mut State, transport: &mut dyn Transport, cancel: &Cancellation) -> Result<usize> {
    transport.set_cancellation(cancel);
    transport.end_review();
    let target = state.target()?.ok_or_else(|| invalid("pair a storage before recovery"))?;
    check_target(transport, &target, cancel)?;
    let mut recovered = 0;
    for (position, pending) in state.pending()? {
        cancel.check()?;
        check_target(transport, &target, cancel)?;
        let operation = &pending.operation;
        let actual = transport.fingerprint(&operation.path, cancel)?;
        let backup = transport.fingerprint(&pending.backup, cancel)?;
        if backup.is_some() && backup != operation.previous { return Err(conflict(format!("sync backup changed at {}", pending.backup))); }
        let wanted = operation.desired.as_ref().and_then(|m| m.fingerprint.as_ref());
        let published = match wanted {
            Some(wanted) => actual.as_ref() == Some(wanted),
            // A completed removal can have lost its backup already, just before journal cleanup.
            None => operation.desired.is_none() && actual.is_none(),
        };
        if published {
            state.published(operation)?;
            transport.published(&operation.path, cancel)?;
            if backup.is_some() { transport.remove_file(&pending.backup)?; }
            discard_stage(transport, &pending)?;
        } else if actual == operation.previous && backup.is_none() {
            discard_stage(transport, &pending)?;
        } else if actual.is_none() && backup.is_some() {
            transport.rename_new(&pending.backup, &operation.path)?;
            discard_stage(transport, &pending)?;
        } else {
            return Err(conflict(format!("external changes prevent sync recovery at {}", operation.path)));
        }
        state.finished(position)?;
        recovered += 1;
    }
    Ok(recovered)
}

/// `approved_plan` binds the confirmation to this exact preview. Removal needs a separate
/// explicit approval, and it remains limited to paths recorded by this profile.
pub fn synchronize(state: &mut State, transport: &mut dyn Transport, plan: &Plan,
    approved_plan: &str, approve_removals: bool, cancel: &Cancellation, progress: &mut (dyn FnMut(Progress) + Send)) -> Result<()> {
    synchronize_with_verification(state, transport, plan, approved_plan, approve_removals, false, cancel, progress)
}

/// Check the approval, device and reviewed sources without writing any files.
pub fn check_approved_plan(state: &State, transport: &mut dyn Transport, plan: &Plan,
    approved_plan: &str, approve_removals: bool, cancel: &Cancellation) -> Result<()> {
    transport.set_cancellation(cancel);
    transport.end_review();
    if approved_plan != plan.id() || (plan.deletion_count() > 0 && !approve_removals) { return Err(conflict("this sync preview has not been approved")); }
    if state.target()?.as_ref().map(|t| &t.id) != Some(&plan.target.id) || state.revision()? != plan.revision {
        return Err(conflict("the sync profile changed after this preview"));
    }
    check_target(transport, &plan.target, cancel)?;
    cancel.check()?;
    check_sources(plan, cancel)
}

fn check_sources(plan: &Plan, cancel: &Cancellation) -> Result<()> {
    for source in plan.source_guards.iter().chain(plan.operations.iter().filter_map(|op| op.source.as_ref())) {
        cancel.check()?; source.check()?;
    }
    Ok(())
}

/// I read copied bytes back only when requested; removing managed files never downloads audio.
pub fn synchronize_with_verification(state: &mut State, transport: &mut dyn Transport, plan: &Plan,
    approved_plan: &str, approve_removals: bool, verify_copies: bool, cancel: &Cancellation,
    progress: &mut (dyn FnMut(Progress) + Send)) -> Result<()> {
    if plan.needs_conversion() { return Err(invalid("the reviewed audio must be converted before syncing")); }
    check_approved_plan(state, transport, plan, approved_plan, approve_removals, cancel)?;
    execute_operations(state, transport, plan, &plan.operations, plan.required_bytes(), 0, verify_copies, cancel, progress)
}

/// Execute one approved plan, staging at most five encoded tracks at a time. The encoder
/// returns a guard that keeps its temporary files alive until their batch is transferred.
pub fn synchronize_with_conversion<E: From<crate::Error>, G>(state: &mut State, transport: &mut dyn Transport, plan: &Plan,
    approved_plan: &str, approve_removals: bool, verify_copies: bool, cancel: &Cancellation,
    mut encode: impl FnMut(&[(&str, &Path)]) -> std::result::Result<(BTreeMap<String, PathBuf>, G), E>,
    progress: &mut (dyn FnMut(Progress) + Send)) -> std::result::Result<(), E> {
    let extension = plan.conversion_extension().ok_or_else(|| invalid("this sync plan has no deferred conversion"))?;
    check_approved_plan(state, transport, plan, approved_plan, approve_removals, cancel)?;
    if state.interrupted()? { return Err(conflict("recover the interrupted sync before starting another").into()); }

    // Review orders media copies first, followed by playlists and then removals.
    let media_count = plan.operations.iter().take_while(|op| op.desired.as_ref().is_some_and(|r| r.kind == AssetKind::Media)).count();
    let (media, remaining) = plan.operations.split_at(media_count);
    let mut completed = 0;
    for batch in media.chunks(CONVERSION_BATCH_SIZE) {
        cancel.check()?;
        check_target(transport, &plan.target, cancel)?;
        let mut sources = Vec::with_capacity(batch.len());
        for operation in batch {
            let record = operation.desired.as_ref().ok_or_else(|| invalid("a reviewed conversion record is missing"))?;
            let Some(source @ crate::model::Source::CheckedFile { path, .. }) = operation.source.as_ref() else {
                return Err(invalid("a reviewed conversion source is missing").into());
            };
            source.check()?;
            sources.push((record.key.as_str(), path.as_path()));
        }
        let (mut outputs, _files) = encode(&sources)?;
        let mut operations = batch.to_vec();
        for operation in &mut operations {
            cancel.check()?;
            let record = operation.desired.as_mut().ok_or_else(|| invalid("a reviewed conversion record is missing"))?;
            let path = outputs.remove(&record.key).ok_or_else(|| invalid("a reviewed conversion output is missing"))?;
            let (output, digest) = crate::plan::encoded_source(path, extension, cancel)?;
            let original = operation.source.replace(output).ok_or_else(|| invalid("a reviewed conversion source is missing"))?;
            original.check()?;
            record.fingerprint = Some(digest);
        }
        if !outputs.is_empty() { return Err(invalid("unexpected conversion outputs").into()); }
        execute_operations(state, transport, plan, &operations, required_bytes(&operations)?, completed, verify_copies, cancel, progress)?;
        completed += operations.len();
    }

    // Do not publish playlists or prune old media if any reviewed source changed during conversion.
    check_sources(plan, cancel)?;
    execute_operations(state, transport, plan, remaining, required_bytes(remaining)?, completed, verify_copies, cancel, progress)?;
    Ok(())
}

fn required_bytes(operations: &[Operation]) -> Result<u64> {
    let mut copies = operations.iter().filter_map(|op| op.desired.as_ref()).peekable();
    let reserve = if copies.peek().is_some() { crate::SPACE_RESERVE } else { 0 };
    copies.try_fold(reserve, |total, record| total.checked_add(record.size()).ok_or_else(|| invalid("sync size overflow")))
}

fn execute_operations(state: &mut State, transport: &mut dyn Transport, plan: &Plan, operations: &[Operation],
    required_bytes: u64, completed: usize, verify_copies: bool, cancel: &Cancellation,
    progress: &mut (dyn FnMut(Progress) + Send)) -> Result<()> {
    if operations.is_empty() { return Ok(()); }
    let total = plan.actions().len();
    let converting = plan.needs_conversion();
    if converting { check_target(transport, &plan.target, cancel)?; }
    let free = transport.available_bytes()?;
    if free < required_bytes { return Err(crate::Error::Space { required:required_bytes, available:free }); }
    for operation in operations {
        cancel.check()?;
        if !converting {
            progress(Progress { completed_files:0, total_files:total, current_path:operation.path.to_string(), transferred_bytes:0, verifying:false });
        }
        if !matches_metadata(transport, &operation.path, operation.previous.as_ref())? {
            return Err(conflict(format!("device content changed after preview at {}", operation.path)));
        }
        // Title-only paths can replace older audio even after a metadata-only review.
        // Check the old bytes before opening the journal so same-size edits are not overwritten.
        if plan.is_metadata_review() && operation.previous.is_some()
            && operation.desired.as_ref().is_some_and(|record| record.kind == crate::AssetKind::Media)
            && transport.fingerprint(&operation.path, cancel)? != operation.previous {
            return Err(conflict(format!("device content changed before replacement at {}", operation.path)));
        }
    }
    state.start(operations)?;
    let pending = state.pending()?;
    for (index, (position, pending)) in pending.iter().enumerate() {
        let index = completed + index;
        cancel.check()?;
        check_target(transport, &plan.target, cancel)?;
        let mut staged = pending.clone();
        let operation = &mut staged.operation;
        progress(Progress { completed_files:index, total_files:total, current_path:operation.path.to_string(), transferred_bytes:0, verifying:false });
        if let Some(wanted) = &mut operation.desired {
            let source = operation.source.as_ref().ok_or_else(|| invalid("sync operation has no source"))?;
            if let Some(parent) = pending.stage.parent() { transport.create_dir_all(&parent)?; }
            let mut input = source.reader()?;
            let mut hashed = crate::source::DigestReader::new(&mut input, cancel);
            let written = transport.write_new(&pending.stage, &mut hashed, wanted.size(), cancel, &mut |bytes| {
                progress(Progress { completed_files:index, total_files:total,
                    current_path:operation.path.to_string(), transferred_bytes:bytes, verifying:false });
            });
            cancel.check()?;
            written?;
            let digest = hashed.finish();
            input.check()?;
            if digest.size != wanted.size() || wanted.fingerprint.as_ref().is_some_and(|expected| expected != &digest) {
                return Err(conflict("sync source changed after review"));
            }
            wanted.fingerprint = Some(digest);
            let valid = if verify_copies {
                transport.fingerprint_with_progress(&pending.stage, cancel, &mut |bytes| {
                    progress(Progress { completed_files:index, total_files:total, current_path:operation.path.to_string(), transferred_bytes:bytes, verifying:true });
                })?.as_ref() == wanted.fingerprint.as_ref()
            } else { matches_metadata(transport, &pending.stage, wanted.fingerprint.as_ref())? };
            if !valid {
                return Err(conflict(format!("transferred bytes failed verification at {}", operation.path)));
            }
        }
        // The real digest becomes durable before any destination or backup rename.
        if operation.desired.is_some() { state.staged(*position, &staged)?; }
        let operation = &staged.operation;
        cancel.check()?;
        check_target(transport, &plan.target, cancel)?;
        if !matches_metadata(transport, &operation.path, operation.previous.as_ref())? {
            return Err(conflict(format!("device content changed before publication at {}", operation.path)));
        }
        if let Some(source) = &operation.source { source.check()?; }
        if operation.previous.is_some() {
            if let Some(parent) = pending.backup.parent() { transport.create_dir_all(&parent)?; }
            transport.rename_new(&operation.path, &pending.backup)?;
        }
        if operation.desired.is_some() {
            if let Some(parent) = operation.path.parent() { transport.create_dir_all(&parent)?; }
            transport.rename_new(&pending.stage, &operation.path)?;
        }
        if !matches_metadata(transport, &operation.path, operation.desired.as_ref().and_then(|m| m.fingerprint.as_ref()))? {
            return Err(conflict(format!("published device content failed verification at {}", operation.path)));
        }
        state.published(operation)?;
        transport.published(&operation.path, cancel)?;
        if operation.previous.is_some() { transport.remove_file(&pending.backup)?; }
        state.finished(*position)?;
        progress(Progress { completed_files:index + 1, total_files:total,
            current_path:operation.path.to_string(), transferred_bytes:operation.desired.as_ref().map_or(0, |m| m.size()), verifying:false });
    }
    Ok(())
}

fn matches_metadata(transport: &mut dyn Transport, path: &RelativePath, expected: Option<&crate::Fingerprint>) -> Result<bool> {
    Ok(match (transport.stat(path)?, expected) {
        (None, None) => true,
        (Some(info), Some(expected)) => !info.directory && info.size == expected.size,
        _ => false,
    })
}
