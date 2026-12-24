//! The mail server's settings on the real program (design §12): this agent's own first boot, run
//! against a layer's files, without a VM. Run by `tools/stalwart/process-test.sh` at each bake,
//! in a network namespace of its own that has the bridge's addresses on its loopback device and
//! no way out.

mod access;
mod harness;
mod lifecycle;

use harness::Mail;

/// One test, as every part needs the ports and the first boot is most of its time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn the_layers_settings_on_the_real_program() {
    let mut mail = Mail::new();
    lifecycle::first_boot_survives_being_cut_short_and_is_done_once(&mut mail).await;
    let fresh = mail.dump().await;

    mail.serve().await;
    let user = mail.make_mailbox("alice", "customer.example").await;
    let other = mail.make_mailbox("bob", "customer.example").await;
    access::only_the_host_reaches_management(&mail, &user).await;
    access::an_app_password_is_for_mail_calendars_and_contacts(&mail, &user).await;
    access::mail_arrives_from_the_host_and_leaves_as_its_owner(&mail, &user, &other).await;
    access::only_the_host_writes_to_the_probe(&mail, &user, &other).await;
    access::the_source_is_offered(&mail, &user).await;
    access::failures_are_logged_and_secrets_are_not(&mail, &user).await;
    mail.stop().await;

    lifecycle::no_default_is_back(&mut mail, &fresh).await;
    lifecycle::a_new_secret_replaces_the_old(&mut mail, &user).await;
    lifecycle::a_restore_makes_clients_start_over_once(&mut mail, &user).await;
}
