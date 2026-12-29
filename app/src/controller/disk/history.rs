//! История ограничена текущим аккаунтом. Обновление и корзина её не меняют.
use super::*;

struct Location {
    path: String,
    query: String,
    deep: bool,
}

#[derive(Default)]
pub(super) struct History {
    back: Vec<Location>,
    forward: Vec<Location>,
}

impl History {
    fn visit(&mut self, current: Location, target: &str) {
        if current.path == target || !current.path.starts_with(ROOT) {
            return;
        }
        if self.back.len() == 100 {
            self.back.remove(0);
        }
        self.back.push(current);
        self.forward.clear();
    }

    fn step(&mut self, current: Location, forward: bool) -> Option<Location> {
        let (from, to) =
            if forward { (&mut self.forward, &mut self.back) } else { (&mut self.back, &mut self.forward) };
        let target = from.pop()?;
        to.push(current);
        Some(target)
    }

    pub(super) fn sync(&self, drive: &DriveUI<'_>) {
        drive.set_can_back(!self.back.is_empty());
        drive.set_can_forward(!self.forward.is_empty());
    }
}

impl Controller {
    fn location(&self) -> Location {
        Location {
            path: self.disk.path.clone(),
            query: self.ui().global::<DriveUI>().get_query().to_string(),
            deep: self.disk.repeat_search,
        }
    }

    pub(super) fn visit_folder(&mut self, path: String) {
        self.disk.history.visit(self.location(), &path);
        self.list_disk(path);
    }

    pub(in crate::controller) fn navigate_disk(&mut self, forward: bool) -> bool {
        let ui = self.ui();
        let drive = ui.global::<DriveUI>();
        if self.view != View::Disk
            || drive.get_tab() != 0
            || drive.get_adding()
            || drive.get_locked()
            || drive.get_dragging()
            || !drive.get_dialog().is_empty()
            || ui.get_ask_visible()
        {
            return false;
        }
        let Some(target) = self.disk.history.step(self.location(), forward) else { return false };
        self.list_disk(target.path);
        if !target.query.is_empty() {
            self.filter_disk(&target.query);
            self.disk.repeat_search = target.deep;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(path: &str) -> Location {
        Location { path: path.into(), query: String::new(), deep: false }
    }

    #[test]
    fn back_restores_search_and_forward_survives_reload_but_not_a_new_branch() {
        let mut h = History::default();
        let found = "disk:/Монтаж/Сцена";
        h.visit(Location { query: "Сцена".into(), deep: true, ..place(ROOT) }, found);
        let origin = h.step(place(found), false).unwrap();
        assert_eq!(origin.path, ROOT);
        assert_eq!(origin.query, "Сцена");
        assert!(origin.deep);
        h.visit(place(ROOT), ROOT);
        assert_eq!(h.step(origin, true).unwrap().path, found);
        h.step(place(found), false).unwrap();
        h.visit(place(ROOT), "disk:/Другая");
        assert!(h.step(place("disk:/Другая"), true).is_none());
        assert_eq!(h.step(place("disk:/Другая"), false).unwrap().path, ROOT);
        assert!(h.step(place(ROOT), false).is_none());
    }
}
