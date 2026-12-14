//! Распаковка ZIP (папка Dropbox без аккаунта) в папку с тем же именем.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::names::{clean_name, long_path};

/// Распаковать `zip` в папку рядом (имя архива без `.zip`). Возвращает папку и число файлов.
pub fn unzip(zip_path: &Path) -> io::Result<(PathBuf, usize)> {
    let dir = zip_path.with_extension("");
    if dir.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Папка {} уже существует. Переместите её и повторите распаковку.", dir.display()),
        ));
    }
    let stage = tempfile::tempdir_in(dir.parent().unwrap_or(Path::new(".")))?;
    let f = File::open(long_path(zip_path))?;
    let mut a = zip::ZipArchive::new(f).map_err(io::Error::other)?;
    let mut files = 0;
    for i in 0..a.len() {
        let mut e = a.by_index(i).map_err(io::Error::other)?;
        // имена из архива чистим так же, как имена из облака; «..» и абсолютные пути отбрасываем
        let raw = e.name().map_err(io::Error::other)?.to_string();
        let parts: Vec<String> =
            raw.split(['/', '\\']).filter(|p| !p.is_empty() && *p != "." && *p != "..").map(clean_name).collect();
        if parts.is_empty() || raw.split(['/', '\\']).any(|p| p == "..") {
            continue;
        }
        let mut out = stage.path().to_owned();
        for part in &parts {
            out.push(part);
        }
        if e.is_dir() {
            fs::create_dir_all(long_path(&out))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(long_path(parent))?;
        }
        let mut w = File::create_new(long_path(&out))?;
        io::copy(&mut e, &mut w)?;
        files += 1;
    }
    fs::rename(stage.path(), long_path(&dir))?;
    Ok((dir, files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn unzips_into_folder() {
        let d = tempfile::tempdir().unwrap();
        let zp = d.path().join("Папка.zip");
        {
            let mut z = zip::ZipWriter::new(File::create(&zp).unwrap());
            let o: zip::write::SimpleFileOptions = Default::default();
            z.add_directory("sub/", o).unwrap();
            z.start_file("sub/a:b.txt", o).unwrap();
            z.write_all(b"hello").unwrap();
            z.start_file("../evil.txt", o).unwrap();
            z.write_all(b"x").unwrap();
            z.finish().unwrap();
        }
        let (dir, n) = unzip(&zp).unwrap();
        assert_eq!(dir, d.path().join("Папка"));
        assert_eq!(n, 1);
        assert_eq!(fs::read(dir.join("sub/a_b.txt")).unwrap(), b"hello");
        assert!(!d.path().join("evil.txt").exists());
    }
}
