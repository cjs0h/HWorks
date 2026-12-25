use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub(super) struct Change {
    pub path: PathBuf,
    pub content: String,
    // What the file holds now. `None` for a file that must not exist yet.
    pub before: Option<String>,
}

// Writes every file, or leaves the disk as it was.
pub(super) fn write_all(changes: &[Change]) -> Result<(), String> {
    let mut folders = Vec::new();
    for (number, change) in changes.iter().enumerate() {
        let written =
            create_folders(&change.path, &mut folders).and_then(|()| match change.before {
                None => create(&change.path, &change.content),
                Some(_) => replace(&change.path, &change.content),
            });
        if let Err(error) = written {
            let mut message = format!("cannot write {:?}: {error}", change.path);
            for change in changes[..number].iter().rev() {
                let undone = match &change.before {
                    None => fs::remove_file(&change.path),
                    Some(before) => replace(&change.path, before),
                };
                if let Err(error) = undone {
                    message.push_str(&format!(
                        "; {:?} could not be restored: {error}",
                        change.path
                    ));
                }
            }
            for folder in folders.iter().rev() {
                // One that is not empty holds something this did not make.
                let _ = fs::remove_dir(folder);
            }
            return Err(message);
        }
    }
    Ok(())
}

fn create_folders(file: &Path, made: &mut Vec<PathBuf>) -> io::Result<()> {
    let missing: Vec<&Path> = file
        .ancestors()
        .skip(1)
        .take_while(|folder| folder.symlink_metadata().is_err())
        .collect();
    for folder in missing.into_iter().rev() {
        fs::create_dir(folder)?;
        made.push(folder.to_owned());
    }
    Ok(())
}

// Never writes over a file, nor through a link put in its place. The file is there whole or
// not at all.
fn create(path: &Path, content: &str) -> io::Result<()> {
    let next = beside(path, content)?;
    // A link is made only where nothing is.
    let made = fs::hard_link(&next, path).or_else(|error| {
        // Not every file system has links.
        if error.kind() != ErrorKind::AlreadyExists && path.symlink_metadata().is_err() {
            fs::rename(&next, path)
        } else {
            Err(error)
        }
    });
    let _ = fs::remove_file(&next);
    made
}

// The content in a new file next to `path`, to be put in its place.
fn beside(path: &Path, content: &str) -> io::Result<PathBuf> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".hworks-new");
    let next = path.with_file_name(name);
    // What a killed run left of this file is not in the way of writing it.
    if fs::read(&next).is_ok_and(|left| content.as_bytes().starts_with(&left)) {
        fs::remove_file(&next)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&next)?;
    file.write_all(content.as_bytes()).inspect_err(|_| {
        let _ = fs::remove_file(&next);
    })?;
    Ok(next)
}

// Through a second file, so that the first one is never half written.
fn replace(path: &Path, content: &str) -> io::Result<()> {
    let next = beside(path, content)?;
    fs::metadata(path)
        .and_then(|now| fs::set_permissions(&next, now.permissions()))
        .and_then(|()| fs::rename(&next, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&next);
        })
}

// Where `folder/name` really is. A link that leads out of `root` is refused.
pub(super) fn within(root: &Path, folder: &Path, name: &str) -> Result<PathBuf, String> {
    let path = folder.join(name);
    match path.symlink_metadata() {
        Ok(found) if found.is_symlink() => path
            .canonicalize()
            .ok()
            .filter(|target| target.starts_with(root))
            .ok_or_else(|| format!("{path:?} is a link that leads out of {root:?}")),
        Ok(_) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(path),
        Err(error) => Err(format!("cannot look at {path:?}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaffold::changes::tests::scratch;

    // What was not there when the command looked may be there when it writes.
    #[test]
    fn a_new_file_never_takes_the_place_of_one_that_is_there() {
        let folder = scratch("guard");
        fs::write(folder.join("taken"), "mine").unwrap();
        let change = |name: &str| Change {
            path: folder.join(name),
            content: "new".to_owned(),
            before: None,
        };

        let written = write_all(&[change("first"), change("taken")]);

        assert!(written.is_err());
        assert_eq!(fs::read_to_string(folder.join("taken")).unwrap(), "mine");
        assert!(!folder.join("first").exists());
        fs::remove_dir_all(folder).unwrap();
    }
}
