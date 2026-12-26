//! Safe, scoped edits to the active TOML configuration tree.

use std::path::{Path, PathBuf};

use crate::ConfigLoader;
use std::fs;
use std::io::Write;
use toml_edit::{DocumentMut, Table};

/// Write a candidate only if the full tree resolves and the original file
/// still matches. The temporary file is created with private permissions.
pub fn save_edit(root: &Path, path: &Path, original: &str, candidate: &str) -> Result<(), String> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    ConfigLoader::validate_edit(root, &path, candidate).map_err(|e| e.to_string())?;
    let mut input = fs::File::open(&path).map_err(|e| e.to_string())?;
    input
        .try_lock()
        .map_err(|_| "configuration is being edited; try again".to_owned())?;
    let meta = input.metadata().map_err(|e| e.to_string())?;
    let mut current = String::new();
    std::io::Read::read_to_string(&mut input, &mut current).map_err(|e| e.to_string())?;
    if current != original || fs::read(&path).map_err(|e| e.to_string())? != original.as_bytes() {
        return Err("file changed on disk; reopen it before saving".into());
    }
    if original == candidate {
        return Ok(());
    }
    let tmp = path.with_file_name(format!(".synora-{}.tmp", synora_core::RunId::new()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(candidate.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{fchown, MetadataExt};
            let created = file.metadata()?;
            if created.uid() != meta.uid() || created.gid() != meta.gid() {
                fchown(&file, Some(meta.uid()), Some(meta.gid()))?;
            }
        }
        file.set_permissions(meta.permissions())?;
        file.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(|e| e.to_string())
}

#[derive(Clone)]
pub struct JobSource {
    pub path: PathBuf,
    pub original: String,
    document: DocumentMut,
    index: Option<usize>,
}

impl JobSource {
    pub fn table_mut(&mut self) -> Result<&mut Table, String> {
        match self.index {
            None => Ok(self.document.as_table_mut()),
            Some(i) => self
                .document
                .get_mut("jobs")
                .and_then(|v| v.as_array_of_tables_mut())
                .and_then(|t| t.get_mut(i))
                .ok_or_else(|| "job table missing".into()),
        }
    }

    pub fn reorder_tables(&mut self) {
        order_tables(self.document.as_table_mut(), &mut 0);
    }

    pub fn save(&self, root: &Path) -> Result<(), String> {
        save_edit(root, &self.path, &self.original, &self.document.to_string())
    }
}

struct SourceFile {
    path: PathBuf,
    original: String,
    document: DocumentMut,
}

fn source_files(root: &Path) -> Result<impl Iterator<Item = Result<SourceFile, String>>, String> {
    let paths = ConfigLoader::sources(root).map_err(|e| e.to_string())?;
    Ok(paths.into_iter().map(|path| {
        let original = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let document = original
            .parse::<DocumentMut>()
            .map_err(|_| "cannot edit non-literal TOML".to_owned())?;
        Ok(SourceFile {
            path,
            original,
            document,
        })
    }))
}

/// Reject deletion of a proxy still used by a job or group. Otherwise a
/// newly dispatched job could silently leave via the default route.
pub fn remove_proxy(root: &Path, name: &str) -> Result<PathBuf, String> {
    let cfg = ConfigLoader::load(root, &Default::default()).map_err(|e| e.to_string())?;
    if cfg.daemon.default_proxy.as_deref() == Some(name)
        || cfg.jobs.iter().any(|j| j.proxy.as_deref() == Some(name))
        || cfg
            .proxy_groups
            .values()
            .any(|group| group.proxies.iter().any(|p| p == name))
    {
        return Err(format!("proxy {name} is still in use"));
    }
    let mut found = None;
    for file in source_files(root)? {
        let mut file = file?;
        if let Some(table) = file
            .document
            .get_mut("proxy")
            .and_then(|item| item.as_table_like_mut())
        {
            if table.remove(name).is_some() {
                if found.is_some() {
                    return Err(format!("proxy {name} is defined in multiple files"));
                }
                found = Some(file);
            }
        }
    }
    let file = found.ok_or_else(|| format!("proxy {name} not found in active configuration"))?;
    save_edit(root, &file.path, &file.original, &file.document.to_string())?;
    Ok(file.path)
}

/// Locate the exact TOML table, never a comment or a backup outside includes.
pub fn job_source(root: &Path, name: &str) -> Result<Option<JobSource>, String> {
    let mut found = None;
    for file in source_files(root)? {
        let SourceFile {
            path,
            original,
            document,
        } = file?;
        let Some(index) = job_index(&document, name)? else {
            continue;
        };
        if found.is_some() {
            return Err(format!("ambiguous configuration for {name}"));
        }
        found = Some(JobSource {
            path,
            original,
            document,
            index,
        });
    }
    Ok(found)
}

fn job_index(doc: &DocumentMut, name: &str) -> Result<Option<Option<usize>>, String> {
    let named = |table: &Table| table.get("name").and_then(|v| v.as_str()) == Some(name);
    let mut result = (doc.contains_key("provider") && named(doc.as_table())).then_some(None);
    if let Some(array) = doc.get("jobs").and_then(|v| v.as_array_of_tables()) {
        for (index, job) in array.iter().enumerate() {
            if named(job) && result.replace(Some(index)).is_some() {
                return Err(format!("ambiguous job {name}"));
            }
        }
    }
    Ok(result)
}

fn strip_job_blocks(text: &str, name: &str) -> Option<String> {
    let mut doc = text.parse::<DocumentMut>().ok()?;
    match job_index(&doc, name).ok()?? {
        None => {
            doc.as_table_mut()
                .retain(|key, _| matches!(key, "include" | "jobs"));
        }
        Some(i) => {
            let jobs = doc.get_mut("jobs")?.as_array_of_tables_mut()?;
            jobs.remove(i);
            if jobs.is_empty() {
                doc.remove("jobs");
            }
        }
    }
    Some(doc.to_string())
}

/// Leave an empty included file in place. A named include or the last
/// match of a glob must still resolve on the next reload.
pub fn remove_job_block(config_path: &Path, job_name: &str) -> Result<Option<PathBuf>, String> {
    let Some(source) = job_source(config_path, job_name)? else {
        return Ok(None);
    };
    let after = strip_job_blocks(&source.original, job_name).ok_or("cannot edit job definition")?;
    save_edit(config_path, &source.path, &source.original, &after)?;
    Ok(Some(source.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_bare_job_preserves_nested_jobs_and_includes() {
        let text = "include = ['extra.toml']\nname = 'a'\nprovider = 'git'\n[[jobs]]\nname = 'b'\nprovider = 'rsync'\n";
        let out = strip_job_blocks(text, "a").unwrap();
        assert!(out.contains("extra.toml"));
        assert!(out.contains("name = 'b'"));
        assert!(!out.contains("name = 'a'"));
    }

    #[test]
    fn strips_one_job_and_keeps_neighbor() {
        let text = "[[jobs]]\nname = \"a\"\nprovider = \"rsync\"\n\n[[jobs]]\nname = \"b\"\nprovider = \"git\"\n";
        let out = strip_job_blocks(text, "a").unwrap();
        assert!(!out.contains("name = \"a\""), "{out}");
        assert!(out.contains("name = \"b\""), "{out}");
        assert_eq!(out.matches("[[jobs]]").count(), 1);
    }

    #[test]
    fn does_not_leave_empty_jobs_header() {
        let text = "[[jobs]]\nname = \"only\"\nprovider = \"rsync\"\n";
        let out = strip_job_blocks(text, "only").unwrap();
        assert!(!out.contains("[[jobs]]"), "{out}");
        assert!(!out.contains("name = \"only\""), "{out}");
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;

    #[test]
    fn proxy_deletion_ignores_comments_and_keeps_referenced_routes() {
        let dir = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        let root = dir.join("synora.toml");
        let child = dir.join("proxy.toml");
        let main = "# [proxy.old] in a comment\ninclude=['proxy.toml']\n[daemon]\ndefault_proxy='active'\n";
        std::fs::write(&root, main).unwrap();
        std::fs::write(
            &child,
            "[proxy.'old']\ntype='direct'\n[proxy.active]\ntype='direct'\n",
        )
        .unwrap();
        assert!(remove_proxy(&root, "active").is_err());
        assert_eq!(remove_proxy(&root, "old").unwrap(), child);
        assert_eq!(std::fs::read_to_string(&root).unwrap(), main);
        let cfg = ConfigLoader::load(&root, &Default::default()).unwrap();
        assert!(cfg.proxies.contains_key("active"));
        assert!(!cfg.proxies.contains_key("old"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleting_a_job_touches_only_its_loaded_table() {
        let root = std::env::temp_dir().join(synora_core::RunId::new().to_string());
        std::fs::create_dir(&root).unwrap();
        let main = root.join("synora.toml");
        let live = root.join("active.toml");
        let ignored = root.join("backup.toml");
        let job = "schedule='manual'\nprovider='script'\ncommand='true'\nstorage='/repo'\n";
        std::fs::write(&main, "include = ['active.toml']\n").unwrap();
        std::fs::write(
            &live,
            format!("[[jobs]]\nname='a'\n{job}\n[[jobs]]\nname='b'\n{job}# name = \"a\"\n"),
        )
        .unwrap();
        let backup = format!("[[jobs]]\nname = \"a\"\n{job}");
        std::fs::write(&ignored, &backup).unwrap();
        assert_eq!(remove_job_block(&main, "a").unwrap(), Some(live.clone()));
        assert!(remove_job_block(&main, "a").unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&ignored).unwrap(), backup);
        let after = crate::ConfigLoader::load(&main, &Default::default()).unwrap();
        assert_eq!(after.jobs.len(), 1);
        assert_eq!(after.jobs[0].name, "b");
        std::fs::remove_dir_all(root).unwrap();
    }
}

fn order_tables(table: &mut toml_edit::Table, position: &mut usize) {
    table.set_position(*position);
    *position += 1;
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(child) => order_tables(child, position),
            toml_edit::Item::ArrayOfTables(tables) => {
                for child in tables.iter_mut() {
                    order_tables(child, position);
                }
            }
            _ => {}
        }
    }
}
