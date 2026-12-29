//! Индексы видимых строк отделены от порядка на Диске. Галочки привязаны к пути.
use super::*;
use std::cmp::Ordering;

fn file_type(item: &Item) -> String {
    if item.is_dir() {
        return "Папка".into();
    }
    std::path::Path::new(&item.name)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "Файл".into(), str::to_uppercase)
}

fn sort_values<T: Ord>(indices: &mut [usize], descending: bool, key: impl Fn(usize) -> Option<T>) {
    // При любом направлении объекты без размера или даты идут в конце группы.
    if descending {
        indices.sort_by_cached_key(|&i| std::cmp::Reverse(key(i)));
    } else {
        indices.sort_by_cached_key(|&i| {
            let value = key(i);
            (value.is_none(), value)
        });
    }
}

// Сцена 2 идёт перед Сценой 10. Сравнение по длине работает даже для длинных номеров кадров.
fn name_order(left: &str, right: &str) -> Ordering {
    fn number(s: &[u8]) -> (&[u8], &[u8]) {
        let (digits, tail) = s.split_at(s.iter().take_while(|b| b.is_ascii_digit()).count());
        (&digits[digits.iter().take_while(|&&b| b == b'0').count()..], tail)
    }
    let (mut a, mut b) = (left.as_bytes(), right.as_bytes());
    while let (Some(x), Some(y)) = (a.first(), b.first()) {
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (n, rest_a) = number(a);
            let (m, rest_b) = number(b);
            let order = n.len().cmp(&m.len()).then_with(|| n.cmp(m));
            if !order.is_eq() {
                return order;
            }
            (a, b) = (rest_a, rest_b);
        } else if x == y {
            (a, b) = (&a[1..], &b[1..]);
        } else {
            return x.cmp(y);
        }
    }
    a.len().cmp(&b.len()).then_with(|| left.cmp(right))
}

#[derive(Default)]
pub(super) struct Files {
    items: Vec<Item>,
    direct: usize,
    visible: Vec<usize>,
    checked: HashSet<String>,
    pub rows: Rc<VecModel<DiskRow>>,
    pub query: String,
    pub sort: usize,
    pub reverse: bool,
    pub revision: u64,
}

impl Files {
    pub fn clear(&mut self, same_folder: bool) {
        self.revision += 1;
        if !same_folder {
            self.checked.clear();
            self.query.clear();
        }
        self.items.clear();
        self.direct = 0;
        self.visible.clear();
        self.rows.set_vec(Vec::new());
    }

    pub fn replace(&mut self, items: Vec<Item>) {
        let present: HashSet<_> = items.iter().map(|it| &it.path).collect();
        self.checked.retain(|path| present.contains(path));
        self.direct = items.len();
        self.items = items;
        self.rebuild();
    }

    pub fn filter(&mut self, text: &str) {
        self.query = text.trim().to_lowercase();
        self.items.truncate(self.direct);
        self.rebuild();
    }

    pub fn sort_by(&mut self, column: usize) {
        self.reverse = if self.sort == column { !self.reverse } else { matches!(column, 1 | 2) };
        self.sort = column;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.revision += 1;
        let items = &self.items;
        let mut names: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let name = item.name.to_lowercase();
                name.contains(&self.query).then_some((i, name))
            })
            .collect();
        names.sort_by(|a, b| name_order(&a.1, &b.1));
        self.visible = names.into_iter().map(|(i, _)| i).collect();
        let desc = self.reverse;
        match self.sort {
            1 => sort_values(&mut self.visible, desc, |i| items[i].size),
            2 => sort_values(&mut self.visible, desc, |i| {
                items[i]
                    .deleted
                    .as_ref()
                    .or(items[i].modified.as_ref())
                    .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
            }),
            3 => sort_values(&mut self.visible, desc, |i| Some(file_type(&items[i]))),
            0 if desc => self.visible.reverse(),
            _ => {}
        }
        self.visible.sort_by_key(|&i| !items[i].is_dir());
        let rows: Vec<_> = self.visible.iter().map(|&i| self.row(i)).collect();
        self.rows.set_vec(rows);
    }

    pub fn extend(&mut self, results: Vec<Item>) {
        if !results.is_empty() {
            self.revision += 1;
        }
        for item in results {
            let i = self.items.len();
            self.items.push(item);
            self.visible.push(i);
            self.rows.push(self.row(i));
        }
    }

    pub fn finish_search(&mut self) {
        self.rebuild();
    }

    pub fn directories(&self) -> Vec<String> {
        self.items[..self.direct].iter().filter(|item| item.is_dir()).map(|item| item.path.clone()).collect()
    }

    fn row(&self, i: usize) -> DiskRow {
        let it = &self.items[i];
        let folder = if it.path.starts_with(TRASH) {
            it.origin_path.as_deref().unwrap_or("").trim_start_matches("disk:")
        } else if i < self.direct {
            ""
        } else {
            parent(&it.path).trim_start_matches("disk:")
        };
        DiskRow {
            name: it.name.as_str().into(),
            kind: file_type(it).into(),
            thumbnail: slint::Image::default(),
            location: folder.into(),
            folder: it.is_dir(),
            size: it.size.map(|n| if n < 1024 { format!("{n} Б") } else { fmt::size(n) }).unwrap_or_default().into(),
            shared: it.shared_link().is_some(),
            date: it
                .deleted
                .as_deref()
                .or(it.modified.as_deref())
                .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
                .map(|t| t.with_timezone(&chrono::Local).format("%d.%m.%Y").to_string())
                .unwrap_or_default()
                .into(),
            checked: self.checked.contains(&it.path),
        }
    }

    pub fn get(&self, row: usize) -> Option<&Item> {
        self.items.get(*self.visible.get(row)?)
    }

    pub fn selected(&self) -> i32 {
        self.visible.iter().filter(|&&i| self.checked.contains(&self.items[i].path)).count() as i32
    }

    pub fn toggle(&mut self, row: usize) {
        let Some(&i) = self.visible.get(row) else { return };
        let path = &self.items[i].path;
        if !self.checked.remove(path) {
            self.checked.insert(path.clone());
        }
        if let Some(mut data) = self.rows.row_data(row) {
            data.checked = self.checked.contains(path);
            self.rows.set_row_data(row, data);
        }
    }

    pub fn toggle_all(&mut self) {
        let clear = self.selected() as usize == self.visible.len();
        for &i in &self.visible {
            let path = &self.items[i].path;
            if clear {
                self.checked.remove(path);
            } else {
                self.checked.insert(path.clone());
            }
        }
        self.rebuild();
    }

    pub fn uncheck(&mut self) {
        self.checked.clear();
        self.rebuild();
    }

    /// Выбранные родитель и потомок дают одну операцию над родителем.
    pub fn targets(&self, one: Option<usize>) -> Vec<&Item> {
        if let Some(i) = one {
            return self.get(i).into_iter().collect();
        }
        // При поиске галочки вне текущей выдачи не участвуют в скачивании.
        let picked: Vec<_> =
            self.visible.iter().map(|&i| &self.items[i]).filter(|item| self.checked.contains(&item.path)).collect();
        let dirs: HashSet<&str> = picked.iter().filter(|it| it.is_dir()).map(|it| it.path.as_str()).collect();
        picked
            .into_iter()
            .filter(|it| {
                let mut ancestor = parent(&it.path);
                while ancestor != ROOT {
                    if dirs.contains(ancestor) {
                        return false;
                    }
                    ancestor = parent(ancestor);
                }
                true
            })
            .collect()
    }

    pub fn downloads(&self, owner: &YandexAccount, base: &str, one: Option<usize>) -> Vec<(LinkRef, PathBuf)> {
        let picked = self.targets(one);
        let mut result = Vec::new();
        for it in &picked {
            let mut ancestor = parent(&it.path);
            let mut components = Vec::new();
            while ancestor != base && ancestor != ROOT {
                if let Some((_, name)) = ancestor.rsplit_once('/') {
                    components.push(gydm_core::names::clean_name(name));
                }
                ancestor = parent(ancestor);
            }
            let relative = if picked.len() == 1 { PathBuf::new() } else { components.into_iter().rev().collect() };
            result.push((it.link(owner), relative));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, kind: &str) -> Item {
        serde_json::from_value(serde_json::json!({
            "path":path, "name":path.rsplit('/').next().unwrap(), "type":kind
        }))
        .unwrap()
    }

    #[test]
    fn numeric_names_size_date_and_extension_keep_folders_first_and_checks_on_paths() {
        let mut f = Files::default();
        let mut a = item("disk:/Сцена 10.jpg", "file");
        let mut b = item("disk:/Сцена 2.MOV", "file");
        a.size = Some(900);
        b.size = Some(200);
        a.modified = Some("2026-01-05T01:00:00+03:00".into());
        b.modified = Some("2026-01-04T23:30:00Z".into());
        f.replace(vec![a, b, item("disk:/Каталог", "dir")]);
        assert_eq!(f.get(1).unwrap().name, "Сцена 2.MOV");
        f.toggle(1);
        f.sort_by(1);
        assert!(f.get(0).unwrap().is_dir() && f.rows.row_data(2).unwrap().checked);
        f.sort_by(2);
        assert_eq!(f.get(1).unwrap().name, "Сцена 2.MOV");
        f.sort_by(3);
        assert_eq!(f.rows.row_data(1).unwrap().kind, "JPG");
        f.sort_by(3);
        assert_eq!(f.rows.row_data(1).unwrap().kind, "MOV");
        assert!(f.get(0).unwrap().is_dir() && f.rows.row_data(1).unwrap().checked);
    }

    #[test]
    fn selection_tracks_visible_paths_across_sort_filter_and_account_change() {
        let mut files = Files::default();
        files.replace(vec![item("disk:/A", "file"), item("disk:/Новое", "file")]);
        files.toggle(0);
        files.filter("НОВ");
        assert_eq!(files.selected(), 0);
        assert_eq!(files.get(0).unwrap().path, "disk:/Новое");
        assert!(files.targets(None).is_empty());
        files.toggle_all();
        files.sort_by(0);
        files.filter("");
        assert_eq!(files.get(0).unwrap().name, "Новое");
        assert_eq!(files.selected(), 2);
        files.clear(true);
        files.replace(vec![item("disk:/A", "file")]);
        assert_eq!(files.selected(), 1);
        files.clear(false);
        files.replace(vec![item("disk:/A", "file")]);
        assert_eq!(files.selected(), 0);
    }

    #[test]
    fn search_downloads_preserve_relative_folders_and_skip_selected_descendants() {
        let mut files = Files::default();
        let owner = YandexAccount { uid: "42".into(), login: "alex".into() };
        files.replace(vec![item("disk:/A", "dir"), item("disk:/B", "dir")]);
        files.filter("Клип");
        files.extend(vec![
            item("disk:/A/Клип", "dir"),
            item("disk:/A/Клип/Клип.mov", "file"),
            item("disk:/B/Клип.mov", "file"),
        ]);
        files.toggle_all();
        let jobs = files.downloads(&owner, ROOT, None);
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].1, PathBuf::from("A"));
        assert_eq!(jobs[1].1, PathBuf::from("B"));
        assert_eq!(files.targets(Some(1))[0].path, "disk:/A/Клип/Клип.mov");
        files.filter("");
        assert_eq!(files.rows.row_count(), 2);
        assert!(files.targets(None).is_empty());
    }
}
