use std::collections::HashSet;
use std::path::{Path, PathBuf};

use fastrace::trace;
use leta_fs::{path_to_uri, uri_to_path};
use leta_lsp::lsp_types::{
    DocumentChanges, DocumentChangeOperation, FileDelete, OneOf, TextEdit, WillDeleteFilesParams,
    WorkspaceEdit,
};
use leta_types::{
    DeleteDirParams, DeleteDirResult, DeleteFileParams, DeleteFileResult, LocationInfo,
};

use super::{is_within_workspace, relative_path, HandlerContext};

/// Delete a single file.
///
/// Returns `false` when the file was already missing and `force` is set.
pub(crate) fn delete_file_impl(
    path: &Path,
    force: bool,
    dry_run: bool,
) -> Result<bool, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Failed to inspect {}: {}", path.display(), e)),
    };

    let metadata = match metadata {
        Some(metadata) => metadata,
        None => {
            if force {
                return Ok(false);
            }
            return Err(format!("File does not exist: {}", path.display()));
        }
    };

    if metadata.is_dir() {
        return Err(format!(
            "Path is a directory: {} (use `leta delete dir`)",
            path.display()
        ));
    }

    if dry_run {
        return Ok(true);
    }

    std::fs::remove_file(path)
        .map_err(|e| format!("Failed to delete {}: {}", path.display(), e))?;

    Ok(true)
}

/// Validate a directory target and return the regular files inside it.
///
/// Returns `None` when the directory is already missing and `force` is set.
/// No filesystem changes are made.
pub(crate) fn inspect_dir_target(
    path: &Path,
    recursive: bool,
    force: bool,
) -> Result<Option<Vec<PathBuf>>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Failed to inspect {}: {}", path.display(), e)),
    };

    let metadata = match metadata {
        Some(metadata) => metadata,
        None => {
            if force {
                return Ok(None);
            }
            return Err(format!("Directory does not exist: {}", path.display()));
        }
    };

    if metadata.file_type().is_symlink() {
        return Err(format!("Refusing to delete symlink: {}", path.display()));
    }

    if !metadata.is_dir() {
        return Err(format!(
            "Not a directory: {} (use `leta delete file`)",
            path.display()
        ));
    }

    if !recursive {
        let mut entries = std::fs::read_dir(path)
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
        if entries.next().is_some() {
            return Err(format!(
                "Directory is not empty: {} (use --recursive)",
                path.display()
            ));
        }
        return Ok(Some(Vec::new()));
    }

    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(path).follow_links(false) {
        let entry =
            entry.map_err(|e| format!("Failed to walk {}: {}", path.display(), e))?;
        if entry.file_type().is_file() {
            files.push(entry.path().to_path_buf());
        }
    }

    Ok(Some(files))
}

pub(crate) fn remove_dir(path: &Path, recursive: bool) -> Result<(), String> {
    let result = if recursive {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_dir(path)
    };

    result.map_err(|e| format!("Failed to delete {}: {}", path.display(), e))
}

/// Refuse to delete the workspace root itself.
pub(crate) fn check_not_workspace_root(path: &Path, workspace_root: &Path) -> Result<(), String> {
    let canonical_root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());

    if let Ok(canonical_target) = path.canonicalize() {
        if canonical_target == canonical_root {
            return Err(format!(
                "Refusing to delete the workspace root: {}",
                path.display()
            ));
        }
    }

    Ok(())
}

async fn find_delete_references(
    ctx: &HandlerContext,
    file_path: &Path,
    workspace_root: &Path,
) -> Option<Vec<LocationInfo>> {
    let workspace = ctx.session.get_workspace_for_file(file_path).await?;
    let client = workspace.client().await?;

    let caps = client.capabilities().await;
    let supports_will_delete = caps
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.file_operations.as_ref())
        .and_then(|operations| operations.will_delete.as_ref())
        .is_some();
    if !supports_will_delete {
        return None;
    }

    let uri = path_to_uri(file_path);
    let response: Option<WorkspaceEdit> = client
        .send_request(
            "workspace/willDeleteFiles",
            WillDeleteFilesParams {
                files: vec![FileDelete {
                    uri: uri.parse().unwrap(),
                }],
            },
        )
        .await
        .ok()
        .flatten();

    let Some(edit) = response else {
        return Some(Vec::new());
    };

    let mut locations = Vec::new();
    let mut seen = HashSet::new();
    collect_edit_locations(&edit, workspace_root, &mut locations, &mut seen);
    locations.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    Some(locations)
}

fn collect_edit_locations(
    edit: &WorkspaceEdit,
    workspace_root: &Path,
    locations: &mut Vec<LocationInfo>,
    seen: &mut HashSet<(String, u32)>,
) {
    if let Some(changes) = &edit.changes {
        for (uri, edits) in changes {
            push_edit_locations(
                &uri_to_path(uri.as_str()),
                edits,
                workspace_root,
                locations,
                seen,
            );
        }
    }

    if let Some(document_changes) = &edit.document_changes {
        match document_changes {
            DocumentChanges::Edits(edits) => {
                for edit in edits {
                    let text_edits: Vec<TextEdit> = edit
                        .edits
                        .iter()
                        .map(|edit| match edit {
                            OneOf::Left(text_edit) => text_edit.clone(),
                            OneOf::Right(annotated) => annotated.text_edit.clone(),
                        })
                        .collect();
                    push_edit_locations(
                        &uri_to_path(edit.text_document.uri.as_str()),
                        &text_edits,
                        workspace_root,
                        locations,
                        seen,
                    );
                }
            }
            DocumentChanges::Operations(ops) => {
                for op in ops {
                    if let DocumentChangeOperation::Edit(edit) = op {
                        let text_edits: Vec<TextEdit> = edit
                            .edits
                            .iter()
                            .map(|edit| match edit {
                                OneOf::Left(text_edit) => text_edit.clone(),
                                OneOf::Right(annotated) => annotated.text_edit.clone(),
                            })
                            .collect();
                        push_edit_locations(
                            &uri_to_path(edit.text_document.uri.as_str()),
                            &text_edits,
                            workspace_root,
                            locations,
                            seen,
                        );
                    }
                }
            }
        }
    }
}

fn push_edit_locations(
    file_path: &Path,
    edits: &[TextEdit],
    workspace_root: &Path,
    locations: &mut Vec<LocationInfo>,
    seen: &mut HashSet<(String, u32)>,
) {
    let path = relative_path(file_path, workspace_root);
    for edit in edits {
        let line = edit.range.start.line + 1;
        if seen.insert((path.clone(), line)) {
            locations.push(LocationInfo::new(path.clone(), line));
        }
    }
}

#[trace]
pub async fn handle_delete_file(
    ctx: &HandlerContext,
    params: DeleteFileParams,
) -> Result<DeleteFileResult, String> {
    let workspace_root = PathBuf::from(&params.workspace_root);
    let file_path = PathBuf::from(&params.path);

    if !file_path.is_absolute() {
        return Err(format!("Path must be absolute: {}", params.path));
    }

    if !is_within_workspace(&file_path, &workspace_root) {
        return Err(format!(
            "Path is outside workspace: {} (workspace: {})",
            file_path.display(),
            workspace_root.display()
        ));
    }

    let file_exists = file_path.is_file();

    let (bytes, line_count) = if file_exists && params.dry_run {
        let bytes = std::fs::metadata(&file_path)
            .ok()
            .map(|metadata| metadata.len());
        let line_count = std::fs::read_to_string(&file_path)
            .ok()
            .map(|content| content.lines().count() as u32);
        (bytes, line_count)
    } else {
        (None, None)
    };

    // Check references before deleting, so real runs report the same thing as
    // dry runs. Returns `None` when no language server can answer.
    let references = if file_exists {
        find_delete_references(ctx, &file_path, &workspace_root).await
    } else {
        None
    };

    let deleted = delete_file_impl(&file_path, params.force, params.dry_run)?;
    let result_path = relative_path(&file_path, &workspace_root);

    let mut notes = Vec::new();
    if deleted {
        match &references {
            None => notes.push("references were not checked (no language server)".to_string()),
            Some(refs) if !refs.is_empty() => {
                let list = refs
                    .iter()
                    .map(|r| format!("{}:{}", r.path, r.line))
                    .collect::<Vec<_>>()
                    .join(", ");
                let noun = if refs.len() == 1 {
                    "reference was"
                } else {
                    "references were"
                };
                notes.push(format!(
                    "{} {} not updated: {}",
                    refs.len(),
                    noun,
                    list
                ));
            }
            Some(_) => {}
        }
    }

    let references = references.unwrap_or_default();

    if params.dry_run || !deleted {
        return Ok(DeleteFileResult {
            deleted,
            path: result_path,
            bytes,
            line_count,
            references,
            notes,
            dry_run: params.dry_run,
        });
    }

    // Best-effort: notify the language server if a workspace is already
    // running for this file. Unsupported file types are deleted without
    // touching a language server.
    if let Some(workspace) = ctx.session.get_workspace_for_file(&file_path).await {
        workspace.close_document(&file_path).await;
        workspace
            .notify_files_changed(&[(
                file_path.clone(),
                leta_lsp::lsp_types::FileChangeType::DELETED,
            )])
            .await;
    }

    Ok(DeleteFileResult {
        deleted,
        path: result_path,
        bytes: None,
        line_count: None,
        references,
        notes,
        dry_run: false,
    })
}

#[trace]
pub async fn handle_delete_dir(
    ctx: &HandlerContext,
    params: DeleteDirParams,
) -> Result<DeleteDirResult, String> {
    let workspace_root = PathBuf::from(&params.workspace_root);
    let dir_path = PathBuf::from(&params.path);

    if !dir_path.is_absolute() {
        return Err(format!("Path must be absolute: {}", params.path));
    }

    if !is_within_workspace(&dir_path, &workspace_root) {
        return Err(format!(
            "Path is outside workspace: {} (workspace: {})",
            dir_path.display(),
            workspace_root.display()
        ));
    }

    check_not_workspace_root(&dir_path, &workspace_root)?;

    let files = inspect_dir_target(&dir_path, params.recursive, params.force)?;
    let exists = files.is_some();
    let files: Vec<PathBuf> = files
        .unwrap_or_default()
        .into_iter()
        .map(|file| file.canonicalize().unwrap_or(file))
        .collect();
    let result_path = relative_path(&dir_path, &workspace_root);

    if params.dry_run {
        let bytes: u64 = files
            .iter()
            .filter_map(|file| std::fs::metadata(file).ok())
            .map(|metadata| metadata.len())
            .sum();
        return Ok(DeleteDirResult {
            deleted: exists,
            path: result_path,
            removed_files: files.len() as u32,
            bytes: Some(bytes),
            notes: vec!["directory deletion does not update references".to_string()],
            dry_run: true,
        });
    }

    if !exists {
        return Ok(DeleteDirResult {
            deleted: false,
            path: result_path,
            removed_files: 0,
            bytes: None,
            notes: Vec::new(),
            dry_run: false,
        });
    }

    // Close documents before removing the files so language servers do not
    // keep stale buffers around.
    for file in &files {
        if let Some(workspace) = ctx.session.get_workspace_for_file(file).await {
            workspace.close_document(file).await;
        }
    }

    remove_dir(&dir_path, params.recursive)?;

    for file in &files {
        if let Some(workspace) = ctx.session.get_workspace_for_file(file).await {
            workspace
                .notify_files_changed(&[(
                    file.clone(),
                    leta_lsp::lsp_types::FileChangeType::DELETED,
                )])
                .await;
        }
    }

    Ok(DeleteDirResult {
        deleted: true,
        path: result_path,
        removed_files: files.len() as u32,
        bytes: None,
        notes: vec!["directory deletion does not update references".to_string()],
        dry_run: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "contents").unwrap();

        assert!(delete_file_impl(&path, false, false).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn missing_file_errors_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.txt");

        let err = delete_file_impl(&path, false, false).unwrap_err();
        assert!(err.contains("does not exist"));
    }

    #[test]
    fn missing_file_is_ok_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.txt");

        assert!(!delete_file_impl(&path, true, false).unwrap());
    }

    #[test]
    fn deletes_file_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "contents").unwrap();

        assert!(delete_file_impl(&path, false, true).unwrap());
        assert!(path.exists());
    }

    #[test]
    fn rejects_directory_as_file() {
        let dir = tempfile::tempdir().unwrap();

        let err = delete_file_impl(dir.path(), false, false).unwrap_err();
        assert!(err.contains("is a directory"));
    }

    #[test]
    fn inspects_empty_directory() {
        let dir = tempfile::tempdir().unwrap();

        let files = inspect_dir_target(dir.path(), false, false).unwrap();
        assert_eq!(files, Some(Vec::new()));
    }

    #[test]
    fn rejects_non_empty_directory_without_recursive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "contents").unwrap();

        let err = inspect_dir_target(dir.path(), false, false).unwrap_err();
        assert!(err.contains("not empty"));
    }

    #[test]
    fn collects_files_recursively() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        std::fs::write(dir.path().join("nested/b.txt"), "b").unwrap();

        let files = inspect_dir_target(dir.path(), true, false)
            .unwrap()
            .unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn missing_directory_errors_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");

        let err = inspect_dir_target(&path, false, false).unwrap_err();
        assert!(err.contains("does not exist"));
    }

    #[test]
    fn missing_directory_is_ok_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");

        assert_eq!(inspect_dir_target(&path, false, true).unwrap(), None);
    }

    #[test]
    fn rejects_symlink_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::create_dir(&target).unwrap();

        if !make_symlink(&target, &link) {
            return;
        }

        let err = inspect_dir_target(&link, true, false).unwrap_err();
        assert!(err.contains("symlink"));
    }

    #[test]
    fn rejects_file_as_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "contents").unwrap();

        let err = inspect_dir_target(&path, false, false).unwrap_err();
        assert!(err.contains("Not a directory"));
    }

    #[test]
    fn removes_directory_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tree");
        std::fs::create_dir_all(path.join("nested")).unwrap();
        std::fs::write(path.join("nested/file.txt"), "contents").unwrap();

        let files = inspect_dir_target(&path, true, false).unwrap().unwrap();
        remove_dir(&path, true).unwrap();

        assert_eq!(files.len(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn rejects_workspace_root() {
        let dir = tempfile::tempdir().unwrap();

        let err = check_not_workspace_root(dir.path(), dir.path()).unwrap_err();
        assert!(err.contains("workspace root"));
    }

    #[test]
    fn allows_directory_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested");
        std::fs::create_dir(&path).unwrap();

        assert!(check_not_workspace_root(&path, dir.path()).is_ok());
    }

    #[cfg(unix)]
    fn make_symlink(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn make_symlink(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }
}
