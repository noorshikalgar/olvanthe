//! Whether one of our menus is open, so tooltips stay out of its way.
//!
//! A right-click menu opens at the pointer, which leaves the pointer over the
//! element it was opened on; after the usual delay that element's tooltip
//! would draw on top of the menu. Menus call [`track_menu`] when built; the
//! tooltips of elements that carry a menu use [`Tip`], which draws nothing
//! while a menu is open.

use std::cell::{Cell, RefCell};

use gpui_kit::{
    component::{menu::PopupMenu, tooltip::Tooltip},
    AnyView, App, AppContext as _, Context, DismissEvent, IntoElement, Render, SharedString,
    Window,
};

thread_local! {
    /// The open menu's number, 0 when none is open.
    static OPEN: Cell<u64> = const { Cell::new(0) };
    static NEXT: Cell<u64> = const { Cell::new(0) };
    /// The row a right-click menu was opened on, so that row stays marked
    /// while its menu is open.
    static FOR: RefCell<Option<SharedString>> = const { RefCell::new(None) };
}

/// [`track_menu`] for a menu that belongs to one row: [`menu_for`] says
/// which, until the menu closes.
pub fn track_menu_for(
    menu: PopupMenu,
    key: impl Into<SharedString>,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let key = key.into();
    FOR.with(|f| *f.borrow_mut() = Some(key.clone()));
    let menu = track_menu(menu, cx);
    let clear = move || {
        FOR.with(|f| {
            let mut f = f.borrow_mut();
            if f.as_ref() == Some(&key) {
                *f = None
            }
        })
    };
    let again = clear.clone();
    let me = cx.entity();
    cx.subscribe(&me, move |_, _, _: &DismissEvent, _| clear())
        .detach();
    cx.on_release(move |_, _| again()).detach();
    menu
}

/// This row's right-click menu is open.
pub fn menu_for(key: &str) -> bool {
    menu_open() && FOR.with(|f| f.borrow().as_deref() == Some(key))
}

/// Marks a menu open until it is dismissed or dropped. Call it first thing
/// in a menu builder.
pub fn track_menu(menu: PopupMenu, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let id = NEXT.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    OPEN.with(|o| o.set(id));
    // A newer menu may have replaced this one; only clear our own mark.
    let clear = move || {
        OPEN.with(|o| {
            if o.get() == id {
                o.set(0)
            }
        })
    };
    // Not `subscribe_self`: its closure holds the menu strongly, so the
    // menu would never be freed.
    let me = cx.entity();
    cx.subscribe(&me, move |_, _, _: &DismissEvent, _| clear())
        .detach();
    cx.on_release(move |_, _| clear()).detach();
    menu
}

pub fn menu_open() -> bool {
    OPEN.with(|o| o.get() != 0)
}

/// A tooltip that stays hidden while a menu is open; otherwise the kit's.
pub struct Tip(SharedString);

impl Tip {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self(text.into())
    }

    pub fn build(self, window: &mut Window, cx: &mut App) -> AnyView {
        if menu_open() {
            cx.new(|_| NoTip).into()
        } else {
            Tooltip::new(self.0).build(window, cx)
        }
    }
}

struct NoTip;

impl Render for NoTip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui_kit::Empty
    }
}
