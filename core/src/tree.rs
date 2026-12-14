//! Дерево загрузки: плоский список узлов в порядке обхода (папки сначала,
//! естественная сортировка), галочки, статусы и прогресс файлов.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{FileStatus, NodeId, RemoteNode, Tree};
use crate::names::{clean_name, extension, leading_number, mask_matches, natural_cmp};

/// Снимок созданного файла. Старые очереди без снимка не дают права на удаление.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedFile {
    pub path: PathBuf,
    len: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

impl OwnedFile {
    pub fn capture(path: &Path) -> Option<Self> {
        let m = std::fs::symlink_metadata(crate::names::long_path(path)).ok()?;
        if !m.is_file() {
            return None;
        }
        Some(Self {
            path: path.to_owned(),
            len: m.len(),
            modified: m.modified().ok()?,
            created: m.created().ok(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&m),
        })
    }

    pub fn unchanged(&self) -> bool {
        Self::capture(&self.path).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub depth: u16,
    /// Конец поддерева (не включая): потомки узла — это `id+1 .. end`.
    pub end: NodeId,
    pub name: String,
    /// Имя на диске: очищенное и уникальное внутри папки.
    pub local: String,
    pub remote: String,
    pub is_dir: bool,
    /// Для папки — сумма известных размеров внутри.
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub sha256: Option<String>,
    /// Только у файлов; у папок галочка вычисляется по содержимому.
    pub selected: bool,
    pub status: FileStatus,
    /// Сколько байт уже лежит на диске.
    pub done: u64,
    pub error: Option<String>,
    #[serde(default)]
    pub owned: Vec<OwnedFile>,
    #[serde(skip)]
    pub fresh: bool,
    pub attempts: u32,
    /// Порядок в очереди: сначала порядок дерева, новые галочки — в конец.
    pub seq: u32,
    pub skip_reason: Option<String>,
    /// После скачивания распаковать ZIP в папку с тем же именем.
    #[serde(default)]
    pub unpack: bool,
}

impl Node {
    pub fn is_file(&self) -> bool {
        !self.is_dir
    }

    /// Файл уже скачан (или пропущен по правилу «Пропустить»).
    pub fn is_finished(&self) -> bool {
        self.is_file() && self.status.is_finished()
    }

    /// Файл надо скачать: отмечен, можно скачать, ещё не готов.
    pub fn wants_download(&self) -> bool {
        self.is_file() && self.selected && self.skip_reason.is_none() && !self.status.is_finished()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    On,
    Off,
    Partial,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobTree {
    pub name: String,
    pub single_file: bool,
    pub note: Option<String>,
    pub nodes: Vec<Node>,
    /// Готовые файлы не трогаются галочками (загрузка уже идёт или закончилась).
    #[serde(skip)]
    pub lock_finished: bool,
}

/// Итоги по отмеченным файлам.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: usize,
    pub bytes: u64,
    pub done_files: usize,
    pub done_bytes: u64,
    pub failed: usize,
    pub active: usize,
    pub dirs: usize,
    pub all_files: usize,
}

impl JobTree {
    pub fn from_remote(tree: &Tree) -> JobTree {
        let mut nodes = Vec::new();
        let mut items: Vec<&RemoteNode> = tree.items.iter().collect();
        sort_items(&mut items);
        push_level(&mut nodes, &items, None, 0);
        let mut t = JobTree {
            name: tree.name.clone(),
            single_file: tree.single_file,
            note: tree.note.clone(),
            nodes,
            lock_finished: false,
        };
        t.recompute_sizes();
        t
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id as usize)
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(id as usize)
    }

    pub fn files(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(|n| n.is_file())
    }

    pub fn children(&self, id: Option<NodeId>) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(move |n| n.parent == id)
    }

    /// Потомки узла (без него самого).
    pub fn descendants(&self, id: NodeId) -> std::ops::Range<usize> {
        match self.get(id) {
            Some(n) => (id as usize + 1)..(n.end as usize),
            None => 0..0,
        }
    }

    /// Путь внутри дерева из имён на диске.
    pub fn rel_parts(&self, id: NodeId) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut cur = self.get(id);
        while let Some(n) = cur {
            parts.push(n.local.as_str());
            cur = n.parent.and_then(|p| self.get(p));
        }
        parts.reverse();
        parts
    }

    /// Путь для журнала: «Папка/файл.mov».
    pub fn rel_display(&self, id: NodeId) -> String {
        let mut parts = Vec::new();
        let mut cur = self.get(id);
        while let Some(n) = cur {
            parts.push(n.name.as_str());
            cur = n.parent.and_then(|p| self.get(p));
        }
        parts.reverse();
        parts.join("/")
    }

    pub fn local_path(&self, root: &Path, id: NodeId) -> PathBuf {
        let mut p = root.to_path_buf();
        for part in self.rel_parts(id) {
            p.push(part);
        }
        p
    }

    /// Галочка папки по содержимому.
    pub fn check_of(&self, id: NodeId) -> Check {
        let Some(n) = self.get(id) else { return Check::Off };
        if n.is_file() {
            return if n.selected { Check::On } else { Check::Off };
        }
        let (mut on, mut off) = (0usize, 0usize);
        for d in &self.nodes[self.descendants(id)] {
            if d.is_file() && d.skip_reason.is_none() {
                if d.selected { on += 1 } else { off += 1 }
            }
        }
        match (on, off) {
            (0, 0) => Check::On,
            (_, 0) => Check::On,
            (0, _) => Check::Off,
            _ => Check::Partial,
        }
    }

    pub fn totals(&self) -> Totals {
        let mut t = Totals::default();
        for n in &self.nodes {
            if n.is_dir {
                t.dirs += 1;
                continue;
            }
            t.all_files += 1;
            if !n.selected || n.skip_reason.is_some() {
                continue;
            }
            let size = n.size.unwrap_or(n.done);
            t.files += 1;
            t.bytes += size;
            match n.status {
                FileStatus::Done | FileStatus::Skipped => {
                    t.done_files += 1;
                    t.done_bytes += size;
                }
                FileStatus::Failed => t.failed += 1,
                FileStatus::Active => t.active += 1,
                FileStatus::Queued => {}
            }
        }
        t
    }

    /// Пересчитать размеры папок как сумму содержимого.
    pub fn recompute_sizes(&mut self) {
        for i in (0..self.nodes.len()).rev() {
            if self.nodes[i].is_dir {
                let mut sum = 0u64;
                for c in self.descendants(i as NodeId) {
                    if self.nodes[c].is_file() {
                        sum += self.nodes[c].size.unwrap_or(0);
                    }
                }
                self.nodes[i].size = Some(sum);
            }
        }
    }

    /// Следующий файл для скачивания по очереди.
    pub fn next_queued(&self) -> Option<NodeId> {
        self.nodes
            .iter()
            .filter(|n| n.wants_download() && n.status == FileStatus::Queued)
            .min_by_key(|n| n.seq)
            .map(|n| n.id)
    }

    pub fn max_seq(&self) -> u32 {
        self.nodes.iter().map(|n| n.seq).max().unwrap_or(0)
    }

    // ---------- галочки ----------

    /// Галочку файла можно менять.
    pub fn editable(&self, n: &Node) -> bool {
        n.is_file() && n.skip_reason.is_none() && !(self.lock_finished && n.status.is_finished())
    }

    /// Отметить или снять узел вместе со всем содержимым. Возвращает изменённые файлы.
    pub fn set_checked(&mut self, id: NodeId, v: bool) -> Vec<NodeId> {
        let Some(n) = self.get(id) else { return vec![] };
        let range = if n.is_dir { self.descendants(id) } else { id as usize..id as usize + 1 };
        self.set_range_files(range, v)
    }

    fn set_range_files(&mut self, range: std::ops::Range<usize>, v: bool) -> Vec<NodeId> {
        let mut changed = Vec::new();
        for i in range {
            if self.editable(&self.nodes[i]) && self.nodes[i].selected != v {
                let n = &mut self.nodes[i];
                n.selected = v;
                changed.push(n.id);
            }
        }
        changed
    }

    pub fn set_all(&mut self, v: bool) -> Vec<NodeId> {
        self.set_range_files(0..self.nodes.len(), v)
    }

    pub fn invert(&mut self) -> Vec<NodeId> {
        let mut changed = Vec::new();
        for i in 0..self.nodes.len() {
            if self.editable(&self.nodes[i]) {
                let n = &mut self.nodes[i];
                n.selected = !n.selected;
                changed.push(n.id);
            }
        }
        changed
    }

    /// «Чётные» (want = 0) / «Нечётные» (want = 1): всё отмечаем, затем в каждой
    /// ветке берём первую папку с числом в начале имени; чётность — по последней цифре,
    /// отмечается или снимается вся ветка. Файлы вне таких папок не трогаются.
    pub fn parity(&mut self, want: u8) -> Vec<NodeId> {
        let before: Vec<bool> = self.nodes.iter().map(|n| n.selected).collect();
        self.set_all(true);
        let tops: Vec<NodeId> = self.children(None).map(|n| n.id).collect();
        self.apply_parity(&tops, want);
        self.nodes.iter().filter(|n| n.is_file() && n.selected != before[n.id as usize]).map(|n| n.id).collect()
    }

    fn apply_parity(&mut self, ids: &[NodeId], want: u8) {
        for &id in ids {
            let n = &self.nodes[id as usize];
            if !n.is_dir {
                continue;
            }
            if let Some(digits) = leading_number(&n.name) {
                let last = digits.as_bytes()[digits.len() - 1] - b'0';
                let v = last % 2 == want;
                self.set_checked(id, v);
            } else {
                let kids: Vec<NodeId> = self.children(Some(id)).map(|c| c.id).collect();
                self.apply_parity(&kids, want);
            }
        }
    }

    /// Оставить отмеченными только файлы, подходящие под условие.
    pub fn only_matching(&mut self, pred: impl Fn(&Node) -> bool) -> Vec<NodeId> {
        let mut changed = Vec::new();
        for i in 0..self.nodes.len() {
            let v = pred(&self.nodes[i]);
            let editable = self.editable(&self.nodes[i]);
            let n = &mut self.nodes[i];
            if editable && n.selected != v {
                n.selected = v;
                changed.push(n.id);
            }
        }
        changed
    }

    pub fn only_mask(&mut self, mask: &str) -> Vec<NodeId> {
        self.only_matching(|n| mask_matches(mask, &n.name))
    }

    pub fn only_extension(&mut self, ext: &str) -> Vec<NodeId> {
        let ext = ext.to_lowercase();
        self.only_matching(|n| extension(&n.name).as_deref() == Some(ext.as_str()))
    }

    /// Расширения файлов в дереве с количеством — для фильтра «по типу».
    pub fn extensions(&self) -> Vec<(String, usize)> {
        let mut m: HashMap<String, usize> = HashMap::new();
        for n in self.files() {
            if let Some(e) = extension(&n.name) {
                *m.entry(e).or_default() += 1;
            }
        }
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }

    /// Shift+клик: все узлы между двумя строками получают значение `v`.
    pub fn set_between(&mut self, a: NodeId, b: NodeId, v: bool) -> Vec<NodeId> {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let end = self.get(hi).map(|n| n.end as usize).unwrap_or(hi as usize + 1);
        self.set_range_files(lo as usize..end.max(hi as usize + 1), v)
    }

    pub fn selection(&self) -> Vec<NodeId> {
        self.files().filter(|n| n.selected).map(|n| n.id).collect()
    }

    /// Применить сохранённый набор отмеченных файлов.
    pub fn apply_selection(&mut self, selected: &[NodeId]) -> Vec<NodeId> {
        let mut want = vec![false; self.nodes.len()];
        for &id in selected {
            if let Some(w) = want.get_mut(id as usize) {
                *w = true;
            }
        }
        self.only_matching(|n| want[n.id as usize])
    }

    /// После «Обновить список с сервера»: перенести галочки и прогресс со старого дерева.
    pub fn merge_from(&mut self, old: &JobTree) {
        let key = |t: &JobTree, id: NodeId| t.rel_parts(id).join("/");
        let mut map: HashMap<String, &Node> = HashMap::new();
        for n in &old.nodes {
            map.insert(key(old, n.id), n);
        }
        let mut seq = 0u32;
        let mut unmatched = Vec::new();
        for i in 0..self.nodes.len() {
            let k = key(self, i as NodeId);
            if !map.contains_key(&k) {
                unmatched.push(i);
            }
            if let Some(o) = map.get(&k) {
                let n = &mut self.nodes[i];
                if n.is_file() {
                    n.selected = o.selected;
                    if o.size == n.size && o.remote == n.remote && o.md5 == n.md5 && o.sha256 == n.sha256 {
                        n.owned = o.owned.clone();
                        n.fresh = o.fresh;
                        n.attempts = o.attempts;
                        n.status = if o.status == FileStatus::Active { FileStatus::Queued } else { o.status };
                        n.done = o.done;
                        n.error = o.error.clone();
                    }
                    n.seq = o.seq;
                    seq = seq.max(o.seq);
                }
            }
        }
        // новые файлы встают в конец очереди
        for i in unmatched {
            if self.nodes[i].is_file() {
                seq += 1;
                self.nodes[i].seq = seq;
            }
        }
    }
}

fn sort_items(items: &mut [&RemoteNode]) {
    items.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| natural_cmp(&a.name, &b.name)));
}

fn push_level(nodes: &mut Vec<Node>, items: &[&RemoteNode], parent: Option<NodeId>, depth: u16) {
    let mut used: HashMap<String, usize> = HashMap::new();
    for it in items {
        let id = nodes.len() as NodeId;
        let local = unique_name(&mut used, clean_name(&it.name), it.is_dir);
        nodes.push(Node {
            id,
            parent,
            depth,
            end: id + 1,
            name: it.name.clone(),
            local,
            remote: it.remote.clone(),
            is_dir: it.is_dir,
            size: it.size,
            md5: it.md5.clone(),
            sha256: it.sha256.clone(),
            selected: !it.is_dir && it.skip_reason.is_none(),
            status: if it.skip_reason.is_some() { FileStatus::Skipped } else { FileStatus::Queued },
            done: 0,
            error: None,
            owned: vec![],
            fresh: false,
            attempts: 0,
            seq: id,
            skip_reason: it.skip_reason.clone(),
            unpack: it.unpack,
        });
        if it.is_dir {
            let mut kids: Vec<&RemoteNode> = it.children.iter().collect();
            sort_items(&mut kids);
            push_level(nodes, &kids, Some(id), depth + 1);
            nodes[id as usize].end = nodes.len() as NodeId;
        }
    }
}

/// В Google Drive в одной папке бывают одинаковые имена — на диске добавляем « (2)».
fn unique_name(used: &mut HashMap<String, usize>, name: String, is_dir: bool) -> String {
    let key = name.to_lowercase();
    let count = used.entry(key).or_insert(0);
    *count += 1;
    if *count == 1 {
        return name;
    }
    let n = *count;
    let candidate = match (is_dir, name.rsplit_once('.')) {
        (false, Some((stem, ext))) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    };
    used.insert(candidate.to_lowercase(), 1);
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str, size: u64) -> RemoteNode {
        RemoteNode::file(name, format!("/{name}"), Some(size))
    }

    fn d(name: &str, kids: Vec<RemoteNode>) -> RemoteNode {
        RemoteNode::dir(name, format!("/{name}"), kids)
    }

    fn sample() -> JobTree {
        JobTree::from_remote(&Tree {
            name: "+".into(),
            single_file: false,
            items: vec![
                f("notes.txt", 2),
                d("10 серия", vec![f("b.mov", 10), f("a.mov", 5)]),
                d("2 серия", vec![f("x.mov", 1)]),
                d("Бонус", vec![d("3 часть", vec![f("y.mov", 3)]), d("4 часть", vec![f("z.mov", 4)])]),
            ],
            note: None,
        })
    }

    #[test]
    fn order_is_dirs_first_natural() {
        let t = sample();
        let names: Vec<_> = t.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "2 серия",
                "x.mov",
                "10 серия",
                "a.mov",
                "b.mov",
                "Бонус",
                "3 часть",
                "y.mov",
                "4 часть",
                "z.mov",
                "notes.txt"
            ]
        );
        assert_eq!(t.nodes[2].size, Some(15));
        assert_eq!(t.nodes[5].size, Some(7));
        assert_eq!(t.rel_display(7), "Бонус/3 часть/y.mov");
        assert_eq!(t.descendants(5), 6..10);
    }

    #[test]
    fn parity_like_scripts() {
        let mut t = sample();
        t.parity(0);
        let sel: Vec<_> = t.files().filter(|n| n.selected).map(|n| n.name.as_str()).collect();
        // 2 и 10 серия, 4 часть внутри «Бонус» и файл вне нумерованных папок
        assert_eq!(sel, ["x.mov", "a.mov", "b.mov", "z.mov", "notes.txt"]);
        t.parity(1);
        let sel: Vec<_> = t.files().filter(|n| n.selected).map(|n| n.name.as_str()).collect();
        assert_eq!(sel, ["y.mov", "notes.txt"]);
    }

    #[test]
    fn folder_checks() {
        let mut t = sample();
        assert_eq!(t.check_of(2), Check::On);
        t.set_checked(3, false);
        assert_eq!(t.check_of(2), Check::Partial);
        t.set_checked(2, false);
        assert_eq!(t.check_of(2), Check::Off);
        let tot = t.totals();
        assert_eq!((tot.files, tot.bytes), (4, 1 + 3 + 4 + 2));
    }

    #[test]
    fn masks_and_ranges() {
        let mut t = sample();
        t.only_mask("*.txt");
        assert_eq!(t.selection(), vec![10]);
        t.set_between(3, 1, true);
        assert_eq!(t.selection(), vec![1, 3, 10]);
        t.only_extension("mov");
        assert_eq!(t.selection().len(), 5);
    }

    #[test]
    fn duplicate_names_get_suffix() {
        let t = JobTree::from_remote(&Tree {
            name: "x".into(),
            items: vec![f("a.txt", 1), f("A.txt", 2), f("con", 1)],
            ..Default::default()
        });
        let locals: Vec<_> = t.nodes.iter().map(|n| n.local.as_str()).collect();
        assert_eq!(locals, ["a.txt", "A (2).txt", "_con"]);
    }

    #[test]
    fn merge_keeps_selection() {
        let mut old = sample();
        old.set_checked(0, false);
        old.nodes[3].status = FileStatus::Done;
        let mut new = sample();
        new.merge_from(&old);
        assert!(!new.nodes[1].selected);
        assert_eq!(new.nodes[3].status, FileStatus::Done);
    }
}
