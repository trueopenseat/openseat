//! The parts and buttons of a space by the person's permissions.

use crate::browser::{drive, require_playwright, skipped};
use crate::plain_hub::PlainHub;
use crate::{ON, complaints_are, input};

#[test]
#[ignore = "T2"]
fn a_log_reader_sees_no_deploy_and_a_secrets_editor_sees_its_button() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let admin = hub.admin_person();
    let seen = drive(
        "roles_spaces.cjs",
        &input(&hub, &[("admin", &admin.cookie)]),
        String::new,
    );
    complaints_are(&seen, vec![]);
}
