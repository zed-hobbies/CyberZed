mod db;
mod store;

use gpui::App;
pub use store::LocalHistoryEntry;
pub use store::LocalHistoryStore;

gpui::actions!(local_history, [OpenLocalHistory]);

pub fn init(cx: &mut App) {
    let store = LocalHistoryStore::new(cx);
    cx.set_global(store);
}
