//! Как показывать загрузки и файлы: тексты, цвета, строки дерева.

use std::collections::{HashMap, HashSet};

use chrono::{Datelike, Local};
use gydm_core::engine::JobSummary;
use gydm_core::fmt;
use gydm_core::tree::{Check, JobTree, Node};
use gydm_core::{FileStatus, JobState, NodeId, ProviderId};
use slint::{Color, SharedString};

use crate::{Badge, DoneItem, JobItem, Row, Service, Stat};

pub fn badge(p: ProviderId) -> Badge {
    let (bg, fg) = match p {
        ProviderId::Yandex => (0xFFCC00, 0x18181B),
        ProviderId::MailRu => (0x005FF9, 0xFFFFFF),
        ProviderId::GDrive => (0x188038, 0xFFFFFF),
        ProviderId::Dropbox => (0xDCE8FF, 0x0047BD),
    };
    Badge {
        code: p.as_str().into(),
        letter: p.letter().into(),
        bg: Color::from_rgb_u8((bg >> 16) as u8, (bg >> 8) as u8, bg as u8),
        fg: Color::from_rgb_u8((fg >> 16) as u8, (fg >> 8) as u8, fg as u8),
    }
}

pub fn services(on: Option<ProviderId>) -> Vec<Service> {
    ProviderId::ALL.iter().map(|p| Service { name: p.title().into(), badge: badge(*p), on: Some(*p) == on }).collect()
}

pub fn state_str(s: JobState) -> &'static str {
    match s {
        JobState::Reading => "reading",
        JobState::Picking => "picking",
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Paused => "paused",
        JobState::Done => "done",
        JobState::Error => "error",
    }
}

fn pct(done: u64, total: u64) -> f32 {
    if total == 0 { 0.0 } else { (done as f64 * 100.0 / total as f64) as f32 }
}

/// Строка очереди в боковой панели.
pub fn job_item(s: &JobSummary) -> JobItem {
    let p = pct(s.done, s.total);
    let (right, status) = match s.state {
        JobState::Running => {
            let mut st = format!("{} · {}", fmt::speed(s.speed), fmt::eta(s.total.saturating_sub(s.done), s.speed));
            if let Some(x) = &s.status
                && x.starts_with("Нет связи")
            {
                st = "Нет связи, жду…".into();
            }
            (format!("{:.0}%", p.floor()), st)
        }
        JobState::Paused => (
            format!("{:.0}%", p.floor()),
            match &s.error {
                Some(e) if e.contains("место") => "Пауза: кончилось место".to_string(),
                _ => format!("Пауза · {} из {}", fmt::size_in_unit_of(s.done, s.total), fmt::size(s.total)),
            },
        ),
        JobState::Queued => (String::new(), format!("В очереди · {} · {}", fmt::files(s.files), fmt::size(s.total))),
        JobState::Error => ("Ошибка".into(), s.error.clone().unwrap_or_default()),
        JobState::Reading => (String::new(), s.status.clone().unwrap_or_else(|| "Читаю ссылку…".into())),
        JobState::Picking => (String::new(), format!("Выбор файлов · {}", fmt::files(s.all_files))),
        JobState::Done => ("100%".into(), "Готово".into()),
    };
    JobItem {
        id: s.id as i32,
        badge: badge(s.provider),
        title: s.name.clone().into(),
        right: right.into(),
        status: status.into(),
        pct: if matches!(s.state, JobState::Queued | JobState::Reading | JobState::Picking) { 0.0 } else { p },
        state: state_str(s.state).into(),
    }
}

/// Время в виде часов: «1:05:03» ч, «12:30» мин, «45» с.
fn clock(secs: u64) -> (String, String) {
    if secs >= 3600 {
        (format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60), " ч".to_string())
    } else if secs >= 60 {
        (format!("{}:{:02}", secs / 60, secs % 60), " мин".to_string())
    } else {
        (secs.to_string(), " с".to_string())
    }
}

pub fn done_item(s: &JobSummary) -> DoneItem {
    let when = s.finished.unwrap_or(s.created);
    let today = Local::now().date_naive();
    let d = when.date_naive();
    let day = if d == today {
        format!("сегодня {}", when.format("%H:%M"))
    } else if Some(d) == today.pred_opt() {
        "вчера".into()
    } else {
        const M: [&str; 12] = ["янв", "фев", "мар", "апр", "мая", "июн", "июл", "авг", "сен", "окт", "ноя", "дек"];
        format!("{} {}", d.day(), M[d.month0() as usize])
    };
    DoneItem {
        id: s.id as i32,
        badge: badge(s.provider),
        title: s.name.clone().into(),
        meta: if s.spent_secs > 0 {
            let (v, u) = clock(s.spent_secs);
            let spent = if s.spent_secs >= 60 { v } else { format!("{v}{u}") };
            format!("{} · за {} · {}", fmt::size(s.total), spent, day)
        } else {
            format!("{} · {}", fmt::size(s.total), day)
        }
        .into(),
    }
}

/// Четыре цифры шапки: скачано, скорость, осталось (после скачивания — затрачено), файлы.
pub fn stats(s: &JobSummary) -> Vec<Stat> {
    let (_, unit) = fmt::size_parts(s.total);
    let speed = if s.state == JobState::Running && s.speed > 0.0 {
        let (v, u) = fmt::size_parts(s.speed as u64);
        (v, format!(" {u}/с"))
    } else {
        ("—".to_string(), String::new())
    };
    let done = s.state == JobState::Done;
    let left = if s.state == JobState::Running && s.speed > 0.0 {
        clock((s.total.saturating_sub(s.done) as f64 / s.speed).round() as u64)
    } else if done {
        clock(s.spent_secs)
    } else {
        ("—".to_string(), String::new())
    };
    vec![
        Stat {
            k: "Скачано".into(),
            v: fmt::size_in_unit_of(s.done, s.total).into(),
            u: format!(" / {} {unit}", fmt::size_in_unit_of(s.total, s.total)).into(),
        },
        Stat { k: "Скорость".into(), v: speed.0.into(), u: speed.1.into() },
        Stat {
            k: if done { "Затрачено" } else { "Осталось" }.into(), v: left.0.into(), u: left.1.into()
        },
        Stat { k: "Файлы".into(), v: s.files_done.to_string().into(), u: format!(" / {}", s.files).into() },
    ]
}

pub fn job_pct(s: &JobSummary) -> f32 {
    pct(s.done, s.total)
}

/// Что видно в дереве: раскрытые папки и поиск.
pub struct TreeView<'a> {
    pub tree: &'a JobTree,
    pub expanded: &'a HashSet<NodeId>,
    pub search: &'a str,
    pub progress: &'a HashMap<NodeId, u64>,
    pub state: JobState,
    pub speed: f64,
    /// Что отмечено в движке; есть — значит, галочки меняли и ещё не подтвердили.
    pub confirmed: Option<&'a HashSet<NodeId>>,
}

impl TreeView<'_> {
    /// Видимые узлы по порядку.
    pub fn visible(&self) -> Vec<NodeId> {
        let q = self.search.trim().to_lowercase();
        if !q.is_empty() {
            return self.tree.files().filter(|n| n.name.to_lowercase().contains(&q)).map(|n| n.id).collect();
        }
        let mut out = Vec::new();
        let mut i = 0usize;
        let nodes = &self.tree.nodes;
        while i < nodes.len() {
            let n = &nodes[i];
            out.push(n.id);
            if n.is_dir && !self.expanded.contains(&n.id) {
                i = n.end as usize;
            } else {
                i += 1;
            }
        }
        out
    }

    pub fn row(&self, id: NodeId) -> Row {
        let n = self.tree.get(id).expect("узел есть");
        let searching = !self.search.trim().is_empty();
        let started = !matches!(self.state, JobState::Picking | JobState::Reading);
        let check = match self.tree.check_of(id) {
            Check::On => 1,
            Check::Off => 0,
            Check::Partial => 2,
        };
        let mut r = Row {
            node: id as i32,
            depth: if searching { 0 } else { n.depth as i32 },
            name: if searching { self.tree.rel_display(id).into() } else { n.name.clone().into() },
            size: n.size.map(fmt::size).unwrap_or_else(|| "—".into()).into(),
            folder: n.is_dir,
            expandable: n.is_dir && n.end > n.id + 1,
            expanded: self.expanded.contains(&id),
            check: if n.skip_reason.is_some() { 0 } else { check },
            status: SharedString::default(),
            kind: 0,
            pct: 0.0,
            active: false,
            can_check: n.skip_reason.is_none(),
            can_retry: false,
            dim: false,
        };
        if n.is_dir {
            // в папке нечего менять: всё уже скачано
            if started && !self.tree.nodes[self.tree.descendants(id)].iter().any(|d| self.tree.editable(d)) {
                r.can_check = false;
                r.dim = true;
            }
            if started {
                let (mut sel, mut done) = (0, 0);
                for d in &self.tree.nodes[self.tree.descendants(id)] {
                    if d.is_file() && d.selected && d.skip_reason.is_none() {
                        sel += 1;
                        if d.status.is_finished() {
                            done += 1;
                        }
                    }
                }
                if sel > 0 {
                    r.status = format!("{done} из {sel} готово").into();
                    r.kind = if done == sel { 1 } else { 0 };
                }
            }
            return r;
        }
        self.file_status(n, &mut r, started);
        r
    }

    fn file_status(&self, n: &Node, r: &mut Row, started: bool) {
        if let Some(why) = &n.skip_reason {
            r.status = why.clone().into();
            return;
        }
        if started && n.status.is_finished() {
            // скачанный файл — серый, галочку не снять и не поставить
            r.can_check = false;
            r.dim = true;
        }
        if let Some(conf) = self.confirmed
            && !n.status.is_finished()
            && n.selected != conf.contains(&n.id)
        {
            r.status = if n.selected { "Отмечен" } else { "Будет снят" }.into();
            r.kind = 4;
            return;
        }
        if !n.selected && !n.status.is_finished() {
            r.status = "Не выбран".into();
            return;
        }
        match n.status {
            FileStatus::Done => {
                r.status = "Готово".into();
                r.kind = 1;
            }
            FileStatus::Skipped => r.status = "Пропущен".into(),
            FileStatus::Failed => {
                r.status = "Ошибка".into();
                r.kind = 2;
                r.can_retry = false;
            }
            FileStatus::Active => {
                let got = self.progress.get(&n.id).copied().unwrap_or(n.done);
                let p = n.size.map(|s| pct(got, s)).unwrap_or(0.0);
                let active = self.progress.len().max(1) as f64;
                let eta =
                    n.size.map(|s| fmt::eta(s.saturating_sub(got), self.speed / active)).unwrap_or_else(|| "—".into());
                r.status = if self.state == JobState::Running {
                    format!("{:.0}% · {eta}", p.floor())
                } else {
                    format!("{:.0}%", p.floor())
                }
                .into();
                r.kind = 3;
                r.pct = p;
                r.active = true;
            }
            FileStatus::Queued => {
                if started {
                    r.status = match n.size {
                        Some(size) if n.done > 0 => format!("В очереди · {:.0}%", pct(n.done, size).floor()),
                        _ => "В очереди".into(),
                    }
                    .into();
                }
            }
        }
    }

    /// Плоский список: имя — путь внутри дерева.
    pub fn flat(&self, filter: impl Fn(&Node) -> bool, error_text: bool) -> Vec<Row> {
        self.tree
            .files()
            .filter(|n| filter(n))
            .map(|n| {
                let mut r = self.row(n.id);
                r.depth = 0;
                r.name = self.tree.rel_display(n.id).into();
                if error_text {
                    r.status = n.error.clone().unwrap_or_else(|| "Ошибка".into()).into();
                    r.can_retry = true;
                }
                r
            })
            .collect()
    }
}
