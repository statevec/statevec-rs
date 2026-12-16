//! A booking Core with two schedule tables. An unpaid order holds its seat
//! until paid or until its hold row falls due; reminders fire on their own
//! table. Build with `tools/sv-core-check/sv-core-build -p statevec --example core_booking`.
#[path = "core_booking/schema.rs"]
mod booking;

#[path = "core_booking/business.rs"]
mod business;

use business::Module;

statevec::api::export_core_plugin!(Module);
