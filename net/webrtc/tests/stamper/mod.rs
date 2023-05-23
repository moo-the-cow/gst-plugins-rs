use gst::glib;
use gst::subclass::prelude::*;

use std::sync::mpsc;

mod imp;

pub const STAMP: u8 = 42;

glib::wrapper! {
    pub struct Stamper(ObjectSubclass<imp::Stamper>) @extends gst_base::BaseTransform, gst::Element, gst::Object;
}

impl Default for Stamper {
    fn default() -> Self {
        glib::Object::new()
    }
}

glib::wrapper! {
    pub struct StampChecker(ObjectSubclass<imp::StampChecker>) @extends gst_base::BaseTransform, gst::Element, gst::Object;
}

impl StampChecker {
    pub fn new() -> (Self, mpsc::Receiver<u8>) {
        let (checked_tx, checked_rx) = mpsc::sync_channel(16);
        let this = glib::Object::new::<StampChecker>();
        *this.imp().checked_tx.lock().unwrap() = Some(checked_tx);

        (this, checked_rx)
    }
}
