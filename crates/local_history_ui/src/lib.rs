mod local_history_view;

use gpui::App;

pub use local_history_view::LocalHistoryDiffView;
pub use local_history_view::LocalHistoryView;

pub fn init(cx: &mut App) {
    local_history_view::init(cx);
}
