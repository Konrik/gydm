//! Сервисы: каждый умеет понять свою ссылку, отдать дерево файлов и прямую ссылку на файл.
//! Новый сервис добавляется одним модулем, остальной код не меняется.

use std::sync::Arc;

use gydm_core::Provider;

pub mod dropbox;
pub mod gdrive;
pub mod mailru;
pub mod util;
pub mod yandex;

/// Все сервисы первой версии.
pub fn all() -> Vec<Arc<dyn Provider>> {
    vec![
        Arc::new(yandex::Yandex::default()),
        Arc::new(mailru::MailRu::default()),
        Arc::new(gdrive::GDrive::default()),
        Arc::new(dropbox::Dropbox::default()),
    ]
}
