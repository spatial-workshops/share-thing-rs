//! A scrolling list of messages that only has widgets for the rows near the visible part.

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    marker::PhantomData,
    rc::Rc,
};

use gtk::{glib, prelude::*, subclass::prelude::*};
use sharething_core::Id;

use crate::row::{MessageRow, RowModel};

/// The rows to list, oldest first.
pub trait Rows {
    fn count(&self) -> usize;
    fn id(&self, index: usize) -> Id;
    fn model(&self, index: usize) -> RowModel;
}

pub enum Update {
    /// The same rows, which may show something else.
    Refresh,
    /// There are other rows than before.
    List,
    /// Another list, which starts at its end.
    Restart,
}

const PADDING: f64 = 16.0;
/// For messages that arrive out of view. Corrected when they come near it.
const ESTIMATED_HEIGHT: f64 = 24.0;
/// Closer to the end than this counts as being there.
const END_DISTANCE: f64 = 20.0;

/// The place of a row. Heights count from the end of the list, so that 0 is below the newest message.
struct Slot {
    id: Id,
    bottom: f64,
    height: f64,
}

impl Slot {
    fn top(&self) -> f64 {
        self.bottom + self.height
    }
}

/// The lowest visible row, which stays where it is when others change.
#[derive(Clone, Copy)]
struct Anchor {
    id: Id,
    /// How far its lower end is above that of the visible part.
    distance: f64,
}

type NewRow = Box<dyn Fn(RowModel) -> MessageRow>;

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::MessageList)]
    pub struct MessageList {
        #[property(override_interface = gtk::Scrollable, nullable, get, set = Self::set_hadjustment)]
        hadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(override_interface = gtk::Scrollable, nullable, get, set = Self::set_vadjustment)]
        vadjustment: RefCell<Option<gtk::Adjustment>>,
        // It always takes the space there is.
        #[property(override_interface = gtk::Scrollable, type = gtk::ScrollablePolicy,
            get = |_| gtk::ScrollablePolicy::Minimum, set = |_: &Self, _: gtk::ScrollablePolicy| {}, builder(gtk::ScrollablePolicy::Minimum))]
        hscroll_policy: PhantomData<gtk::ScrollablePolicy>,
        // It always takes the space there is.
        #[property(override_interface = gtk::Scrollable, type = gtk::ScrollablePolicy,
            get = |_| gtk::ScrollablePolicy::Minimum, set = |_: &Self, _: gtk::ScrollablePolicy| {}, builder(gtk::ScrollablePolicy::Minimum))]
        vscroll_policy: PhantomData<gtk::ScrollablePolicy>,

        value_changed: RefCell<Option<glib::SignalHandlerId>>,
        pub(super) source: RefCell<Option<Rc<dyn Rows>>>,
        pub(super) new_row: OnceCell<NewRow>,
        pub(super) moved: OnceCell<Box<dyn Fn()>>,
        /// Every row that has been measured, newest first.
        pub(super) slots: RefCell<Vec<Slot>>,
        pub(super) rows: RefCell<HashMap<Id, MessageRow>>,
        size: Cell<(i32, i32)>,
        /// How far the visible part is above the end of the list.
        pub(super) offset: Cell<f64>,
        /// None at the end of the list, which then stays visible.
        pub(super) anchor: Cell<Option<Anchor>>,
        is_allocating: Cell<bool>,
        is_scheduled: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MessageList {
        const NAME: &'static str = "ShareThingMessageList";
        type Type = super::MessageList;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);
    }

    #[glib::derived_properties]
    impl ObjectImpl for MessageList {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_overflow(gtk::Overflow::Hidden);
        }

        fn dispose(&self) {
            for row in self.rows.take().into_values() {
                row.widget().unparent();
            }
        }
    }

    impl ScrollableImpl for MessageList {}

    impl WidgetImpl for MessageList {
        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            // It takes the space there is. The width matters, because a row can't be narrower than what it shows.
            let minimum = match orientation {
                gtk::Orientation::Horizontal => {
                    self.rows.borrow().values().map(|row| row.widget().measure(orientation, -1).0).max().unwrap_or(0)
                }
                _ => 0,
            };
            (minimum, minimum, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _: i32) {
            let (old_width, _) = self.size.replace((width, height));
            if old_width != width {
                // Rows that have no widget are measured again when they come near.
                let rows = self.rows.borrow();
                let mut slots = self.slots.borrow_mut();
                let end = slots.iter().rposition(|slot| rows.contains_key(&slot.id)).map_or(0, |index| index + 1);
                slots.truncate(end);
            }
            self.is_allocating.set(true);
            self.measure_rows();
            self.place();
            self.configure();
            self.is_allocating.set(false);

            let offset = self.offset.get();
            for slot in self.slots.borrow().iter() {
                if let Some(row) = self.rows.borrow().get(&slot.id) {
                    let y = height as f64 - (slot.top() - offset);
                    let transform = gtk::gsk::Transform::new().translate(&gtk::graphene::Point::new(0.0, y as f32));
                    row.widget().allocate(width, slot.height as i32, -1, Some(transform));
                }
            }
            if !self.is_covered() {
                // Widgets can't be added during a layout.
                self.schedule();
            }
        }
    }

    impl MessageList {
        fn set_hadjustment(&self, adjustment: Option<gtk::Adjustment>) {
            self.hadjustment.replace(adjustment);
        }

        fn set_vadjustment(&self, adjustment: Option<gtk::Adjustment>) {
            let old = self.vadjustment.replace(adjustment.clone());
            if let Some((old, handler)) = old.zip(self.value_changed.take()) {
                old.disconnect(handler);
            }
            let Some(adjustment) = adjustment else { return };
            let handler = adjustment.connect_value_changed(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |adjustment| this.scrolled(adjustment.value())
            ));
            self.value_changed.replace(Some(handler));
        }

        fn scrolled(&self, value: f64) {
            if self.is_allocating.get() {
                return;
            }
            self.offset.set((-value - self.height()).max(0.0));
            self.remember_place();
            if self.is_covered() {
                self.obj().queue_allocate();
            } else {
                self.arrange();
            }
            self.moved();
        }

        fn moved(&self) {
            if let Some(moved) = self.moved.get() {
                moved();
            }
        }

        pub(super) fn height(&self) -> f64 {
            self.size.get().1 as f64
        }

        /// The slot at a height, or the nearest one.
        fn slot_at(slots: &[Slot], y: f64) -> usize {
            slots.partition_point(|slot| slot.top() <= y).min(slots.len().saturating_sub(1))
        }

        fn remember_place(&self) {
            let offset = self.offset.get();
            let slots = self.slots.borrow();
            let anchor = (offset > END_DISTANCE && !slots.is_empty()).then(|| {
                let slot = &slots[Self::slot_at(&slots, offset)];
                Anchor { id: slot.id, distance: slot.bottom - offset }
            });
            self.anchor.set(anchor);
        }

        /// Measures the rows that have a widget. If a height is different, a list that is at its end goes back there.
        fn measure_rows(&self) {
            let width = self.size.get().0;
            let mut changed = false;
            for slot in self.slots.borrow_mut().iter_mut() {
                if let Some(row) = self.rows.borrow().get(&slot.id) {
                    let height = row.widget().measure(gtk::Orientation::Vertical, width).1 as f64;
                    changed |= height != slot.height;
                    slot.height = height;
                }
            }
            if changed && self.anchor.get().is_none() {
                self.offset.set(0.0);
            }
        }

        /// Stacks the slots, and finds the offset that keeps the anchor where it was.
        fn place(&self) {
            let mut slots = self.slots.borrow_mut();
            let mut bottom = PADDING;
            for slot in slots.iter_mut() {
                slot.bottom = bottom;
                bottom = slot.top();
            }
            if let Some(anchor) = self.anchor.get()
                && let Some(slot) = slots.iter().find(|slot| slot.id == anchor.id)
            {
                self.offset.set(slot.bottom - anchor.distance);
            }
            // While older rows are missing, there is more above than is known.
            let count = self.source.borrow().as_ref().map_or(0, |source| source.count());
            let highest = (bottom + PADDING - self.height()).max(0.0);
            if slots.len() >= count {
                self.offset.set(self.offset.get().min(highest));
            }
            self.offset.set(self.offset.get().max(0.0));
        }

        /// Tells the scroll bar. Its values are negative, because the list starts at its end. This way, nothing that
        /// is already there gets another value when older messages are added above it.
        fn configure(&self) {
            let Some(adjustment) = self.vadjustment.borrow().clone() else { return };
            let height = self.height();
            let content = self.slots.borrow().last().map_or(0.0, |slot| slot.top() + PADDING).max(height);
            let value = -self.offset.get() - height;
            adjustment.configure(value, -content, 0.0, height * 0.1, height * 0.9, height);
        }

        /// Whether every row near the visible part has a widget.
        fn is_covered(&self) -> bool {
            let (offset, height) = (self.offset.get(), self.height());
            let (slots, rows) = (self.slots.borrow(), self.rows.borrow());
            let count = self.source.borrow().as_ref().map_or(0, |source| source.count());
            if slots.len() < count && slots.last().map_or(0.0, |slot| slot.top()) < offset + 1.5 * height {
                return false;
            }
            let near = slots[Self::slot_at(&slots, offset - 0.5 * height)..].iter();
            near.take_while(|slot| slot.bottom < offset + 1.5 * height).all(|slot| rows.contains_key(&slot.id))
        }

        fn schedule(&self) {
            if self.is_scheduled.replace(true) {
                return;
            }
            let this = self.obj().downgrade();
            glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
                if let Some(this) = this.upgrade() {
                    this.imp().is_scheduled.set(false);
                    this.imp().arrange();
                }
                glib::ControlFlow::Break
            });
        }

        /// Adds widgets for a window's height above and below the visible part, and removes those further away.
        pub(super) fn arrange(&self) {
            let Some(source) = self.source.borrow().clone() else { return };
            let height = self.height();
            if height == 0.0 {
                return;
            }
            // Rows that were estimated can turn out to have another height, which can bring others near.
            for _ in 0..20 {
                self.measure_rows();
                self.place();
                if !self.add_rows(&*source, self.offset.get() - height, self.offset.get() + 2.0 * height) {
                    break;
                }
            }
            let (low, high) = (self.offset.get() - 1.5 * height, self.offset.get() + 2.5 * height);
            let kept: HashSet<Id> = {
                let slots = self.slots.borrow();
                slots.iter().filter(|slot| slot.top() >= low && slot.bottom <= high).map(|slot| slot.id).collect()
            };
            self.remove_rows(|id| !kept.contains(&id));
            self.obj().queue_resize();
        }

        pub(super) fn remove_rows(&self, is_unwanted: impl Fn(Id) -> bool) {
            // Removing a widget can move the focus, which must not find the rows borrowed.
            let removed: Vec<_> = self.rows.borrow_mut().extract_if(|id, _| is_unwanted(*id)).collect();
            for (_, row) in removed {
                row.widget().unparent();
            }
        }

        /// Returns whether any were added.
        fn add_rows(&self, source: &dyn Rows, low: f64, high: f64) -> bool {
            let width = self.size.get().0;
            let mut added = false;
            let mut add = |index: usize| {
                let row = self.new_row.get().expect("set when created")(source.model(source.count() - 1 - index));
                row.widget().set_parent(&*self.obj());
                let height = row.widget().measure(gtk::Orientation::Vertical, width).1 as f64;
                self.rows.borrow_mut().insert(source.id(source.count() - 1 - index), row);
                added = true;
                height
            };
            let start = Self::slot_at(&self.slots.borrow(), low);
            let known = self.slots.borrow().len();
            for index in start..known {
                let (id, bottom) = (self.slots.borrow()[index].id, self.slots.borrow()[index].bottom);
                if bottom > high {
                    return added;
                }
                if !self.rows.borrow().contains_key(&id) {
                    let height = add(index);
                    self.slots.borrow_mut()[index].height = height;
                }
            }
            loop {
                let (count, top) = {
                    let slots = self.slots.borrow();
                    (slots.len(), slots.last().map_or(PADDING, |slot| slot.top()))
                };
                if count >= source.count() || top >= high {
                    return added;
                }
                let height = add(count);
                let id = source.id(source.count() - 1 - count);
                self.slots.borrow_mut().push(Slot { id, bottom: top, height });
            }
        }

        /// Finds places for new messages among the measured ones, and closes the gaps that deleted ones leave.
        pub(super) fn replace_slots(&self, source: &dyn Rows) {
            let mut slots = self.slots.borrow_mut();
            let Some(oldest) = slots.last().map(|slot| slot.id) else { return };
            let heights: HashMap<Id, f64> = slots.iter().map(|slot| (slot.id, slot.height)).collect();
            slots.clear();
            let mut measured = 0;
            for id in (0..source.count()).rev().map(|index| source.id(index)) {
                let height = heights.get(&id);
                slots.push(Slot { id, bottom: 0.0, height: *height.unwrap_or(&ESTIMATED_HEIGHT) });
                if height.is_some() {
                    measured = slots.len();
                }
                if id == oldest {
                    break;
                }
            }
            // If the oldest one is gone, this went on too far.
            slots.truncate(measured);
        }
    }
}

glib::wrapper! {
    pub struct MessageList(ObjectSubclass<imp::MessageList>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl MessageList {
    /// `moved` is called when the user scrolls.
    pub fn new(new_row: impl Fn(RowModel) -> MessageRow + 'static, moved: impl Fn() + 'static) -> Self {
        let list: Self = glib::Object::new();
        let _ = list.imp().new_row.set(Box::new(new_row));
        let _ = list.imp().moved.set(Box::new(moved));
        list
    }

    pub fn update(&self, source: Rc<dyn Rows>, update: Update) {
        let list = self.imp();
        list.source.replace(Some(source.clone()));
        match update {
            Update::Refresh => {}
            Update::List => {
                list.replace_slots(&*source);
                let ids: HashSet<Id> = list.slots.borrow().iter().map(|slot| slot.id).collect();
                list.remove_rows(|id| !ids.contains(&id));
                // Keep the place of a deleted row with the one that was above it.
                if list.anchor.get().is_some_and(|anchor| !ids.contains(&anchor.id)) {
                    list.anchor.set(None);
                    let offset = list.offset.get();
                    let slots = list.slots.borrow();
                    let above = slots.iter().find(|slot| slot.top() > offset && slot.bottom > 0.0);
                    list.anchor.set(above.map(|slot| Anchor { id: slot.id, distance: slot.bottom - offset }));
                }
            }
            Update::Restart => {
                list.remove_rows(|_| true);
                list.slots.borrow_mut().clear();
                list.anchor.set(None);
                list.offset.set(0.0);
            }
        }
        for (index, slot) in list.slots.borrow().iter().enumerate() {
            if let Some(row) = list.rows.borrow().get(&slot.id) {
                row.show(source.model(source.count() - 1 - index));
            }
        }
        list.arrange();
    }

    pub fn scroll_to_end(&self) {
        self.imp().anchor.set(None);
        self.imp().offset.set(0.0);
        self.imp().arrange();
    }

    pub fn is_far_from_end(&self) -> bool {
        self.imp().offset.get() > self.imp().height()
    }

    /// How many rows have a widget.
    pub fn loaded(&self) -> usize {
        self.imp().rows.borrow().len()
    }
}
