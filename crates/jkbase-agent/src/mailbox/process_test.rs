//! The mail server's settings on the real program (design §12): this agent's own first boot, run
//! against a layer's files, without a VM. Run by `tools/stalwart/process-test.sh` at each bake,
//! in a network namespace of its own that has the bridge's addresses on its loopback device and
//! no way out.

mod access;
mod collections;
mod dav;
mod delivery;
mod downloads;
mod export;
mod going;
mod harness;
mod hold;
mod junk;
mod lifecycle;
mod management;
mod memory;
mod mix;
mod own_address;
mod passing;
mod passwords;
mod probe;
mod queue;
mod requests;
mod restored;
mod sign_ins;
mod uploads;

use harness::Mail;

/// The tests share the ports, so the script runs them one after another.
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
    own_address::the_header_from_is_the_senders_own(&mail, &user).await;
    access::only_the_host_writes_to_the_probe(&mail, &user, &other).await;
    access::the_source_is_offered(&mail, &user).await;
    access::failures_are_logged_and_secrets_are_not(&mail, &user).await;
    sign_ins::wrong_passwords_are_counted_exactly(&mail, &user).await;
    mail.stop().await;

    lifecycle::no_default_is_back(&mut mail, &fresh).await;
    lifecycle::a_new_secret_replaces_the_old(&mut mail, &user).await;
    lifecycle::a_restore_makes_clients_start_over_once(&mut mail, &user).await;
}

/// The one administrator of the first boot, whatever its random password is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn the_recovery_administrator_of_the_real_program() {
    let mut mail = Mail::new();
    lifecycle::a_refused_recovery_administrator_is_an_error_at_once(&mut mail).await;
    lifecycle::any_recovery_password_lets_in(&mut mail).await;
}

/// Mail on its way in, by the host's own LMTP client.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn the_hosts_letters_reach_the_real_program() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let user = mail.make_mailbox("alice", "customer.example").await;
    delivery::a_letter_arrives_whole_or_the_host_hears_why(&mail, &user).await;
    let other = mail.make_mailbox("bob", "customer.example").await;
    delivery::the_largest_letter_fits(&mail, &other).await;
    mail.stop().await;
}

/// Where a letter goes by the edge's word and the spam filter's, once the filter has its rules.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_the_edge_says_failed_is_junk_and_nothing_is_lost() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.wait_for_rules(lifecycle::RULES).await;
    mail.serve().await;
    let user = mail.make_mailbox("alice", "customer.example").await;
    let other = mail.make_mailbox("bob", "customer.example").await;
    junk::only_a_fail_goes_to_junk(&user).await;
    junk::no_score_loses_a_letter(&user).await;
    junk::a_failed_letter_joins_no_conversation(&user).await;
    junk::a_colleagues_forged_word_loses_nothing(&user, &other).await;
    mail.stop().await;
}

/// The host's own probes (design §5.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn the_probes_account_is_emptied_and_made_anew() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let user = mail.make_mailbox("alice", "customer.example").await;
    probe::emptied_and_nobody_elses_is(&mail, &user).await;
    probe::made_anew_it_takes_letters_again(&mut mail, &user).await;
    probe::read_back_and_all_is_there(&mut mail, &user).await;
    mail.stop().await;
}

/// The host's own client and reconcile logic (`jkbase-mail-admin`) against the real program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn the_host_brings_the_real_program_in_line() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    management::a_run_cut_anywhere_is_made_good_by_the_next(&mail).await;
    management::what_was_changed_by_hand_is_put_right(&mail).await;
    management::a_closed_mailbox_does_as_little_as_it_should(&mail).await;
    passwords::the_hosts_app_passwords_begin_and_end_when_it_says(&mut mail).await;
    passwords::a_cut_run_never_calls_a_way_in_shut_that_is_open(&mail).await;
    passwords::one_made_by_halves_is_gone_after_the_next_run(&mail).await;
    mail.stop().await;
}

/// A whole mailbox, read as the host's export does (design §8.5).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn an_export_reads_everything_and_can_do_nothing_else() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let person = export::Person::new(&mail).await;
    person.everything_is_read_byte_for_byte().await;
    person.what_changes_meanwhile_isnt_left_out().await;
    let dav = person.calendars_and_contacts_are_read_as_a_client_gets_them();
    dav.await;
    person.its_password_only_reads(&mail).await;
    person.an_app_password_gained_nothing().await;
    person.its_password_ends(&mail).await;
    mail.stop().await;
}

/// Calendars and contacts as clients get them: through the platform's proxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn calendars_and_contacts_through_the_proxy() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let user = mail.make_mailbox("alice", "customer.example").await;
    let other = mail.make_mailbox("bob", "customer.example").await;
    let host = dav::Host::start().await;
    host.events_and_contacts_come_change_and_go(&user).await;
    host.nothing_else_is_there(&user, &other).await;
    host.a_password_that_is_gone_is_refused(&mail, &user).await;
    mail.stop().await;
}

/// Apart, as it changes the settings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn a_check_of_a_message_that_breaks_off_refuses_it() {
    own_address::a_check_that_breaks_off_refuses().await;
}

/// The loads below, on a program of their own. A load that a program doesn't get through fails after
/// `minutes`, with the program's log, and doesn't hang.
async fn on_the_real_program(minutes: u64, load: impl AsyncFnOnce(&mut Mail)) {
    let mut mail = Mail::new();
    let all = async {
        mail.prepare().await.unwrap();
        mail.serve().await;
        load(&mut mail).await;
        mail.stop().await;
    };
    let most = std::time::Duration::from_secs(minutes * 60);
    let done = tokio::time::timeout(most, all).await;
    assert!(done.is_ok(), "not done after {minutes} minutes");
}

/// Letters that are all new words, by mail programs and from outside, with a restart in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn letters_keep_the_real_program_to_its_memory() {
    on_the_real_program(8, async |mail| {
        memory::many_words_keep_to_it(mail).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn uploads_at_once_keep_the_real_program_to_its_memory() {
    on_the_real_program(6, async |mail| {
        uploads::many_at_once_keep_to_the_memory(mail).await;
        uploads::commands_that_wait_keep_to_the_memory(mail).await;
        uploads::hundreds_of_slow_connections_keep_to_the_memory(mail).await;
    })
    .await;
}

/// Who sends letters over IMAP, in whatever way, keeps nobody else from it, and no part of a letter
/// that isn't stored is taken for anything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn uploads_leave_the_others_alone() {
    on_the_real_program(8, async |mail| {
        uploads::who_never_ends_a_letter_keeps_nobody_out(mail).await;
        uploads::silent_and_slow_ones_keep_nobody_out(mail).await;
        uploads::nothing_of_a_refused_letter_is_a_command(mail).await;
        uploads::a_full_mailbox_is_the_only_one_that_is_full(mail).await;
        uploads::a_letter_that_waits_gives_up_its_room(mail).await;
        uploads::a_crash_leaves_nothing_of_a_letter(mail).await;
    })
    .await;
}

/// To measure by hand: one load of letters, as `LOAD_LETTERS` and the others in
/// process_test/memory.rs say. Does nothing without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn how_much_memory_letters_take() {
    if std::env::var_os("LOAD_LETTERS").is_none() {
        return;
    }
    on_the_real_program(60, async |mail| {
        memory::measured(mail).await;
    })
    .await;
}

/// Hundreds of connections that read nothing of what they ask for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn unread_answers_keep_the_real_program_to_its_memory() {
    // Ten of its loads wait a minute first, for the server to take as many commands again.
    on_the_real_program(40, async |mail| {
        downloads::unread_answers_keep_to_the_memory(mail, 60).await;
    })
    .await;
}

/// Whoever asks for letters, and however they read them, gets them right.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn letters_come_whole_and_right() {
    on_the_real_program(10, async |mail| {
        downloads::letters_come_byte_for_byte(mail).await;
        going::a_letter_that_goes_is_never_sent_wrong(mail).await;
        downloads::slow_ones_get_it_all_and_cut_ones_keep_nothing(mail).await;
    })
    .await;
}

/// Calendars that are asked for many times over, and not read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn unread_calendars_keep_the_real_program_to_its_memory() {
    on_the_real_program(6, async |mail| {
        downloads::unread_calendars_keep_to_the_memory(mail).await;
    })
    .await;
}

/// To measure by hand: how long a mail program takes for a whole mailbox. Does nothing without
/// `LOAD_SYNC`, the number of small letters.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn how_long_a_whole_mailbox_takes() {
    if std::env::var_os("LOAD_SYNC").is_none() {
        return;
    }
    on_the_real_program(60, async |mail| {
        downloads::sync(mail).await;
    })
    .await;
}

/// Requests about calendars whose bodies come slowly, at their largest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn request_bodies_keep_the_real_program_to_its_memory() {
    on_the_real_program(6, async |mail| {
        passing::bodies_that_come_slowly_keep_to_the_memory(mail).await;
    })
    .await;
}

/// Letters that mailboxes send, large ones and ones that never end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn submissions_leave_the_others_alone() {
    on_the_real_program(6, async |mail| {
        passing::submissions_keep_nobody_out(mail).await;
    })
    .await;
}

/// A large calendar over a slow connection, while others hold the room for answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn a_slow_reader_gets_all_of_a_calendar() {
    on_the_real_program(6, async |mail| {
        passing::a_slow_reader_gets_a_large_calendar(mail).await;
    })
    .await;
}

/// Everything that takes memory, at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn everything_at_once_keeps_the_real_program_to_its_memory() {
    on_the_real_program(12, async |mail| {
        mix::everything_at_once_keeps_to_the_memory(mail).await;
    })
    .await;
}

/// Requests that ask for as much as they can, each from several mailboxes at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_a_request_may_find_out() {
    on_the_real_program(8, async |mail| {
        requests::propfind(mail).await;
    })
    .await;
}

/// And those that change properties, make calendars and lock them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_a_request_may_change() {
    on_the_real_program(8, async |mail| {
        requests::changes(mail).await;
    })
    .await;
}

/// And those that ask for events and cards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_a_report_may_ask_for() {
    on_the_real_program(12, async |mail| {
        requests::reports(mail).await;
    })
    .await;
}

/// And those that store events and cards, or ask when people are busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_a_request_may_store() {
    on_the_real_program(10, async |mail| {
        requests::stored(mail).await;
    })
    .await;
}

/// And those that copy, move and delete large calendars.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_a_request_may_copy() {
    on_the_real_program(10, async |mail| {
        requests::copies(mail).await;
    })
    .await;
}

/// A large calendar and address book, as the usual programs read them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn large_calendars_are_synced_whole() {
    on_the_real_program(12, async |mail| {
        requests::a_large_calendar_and_address_book_are_synced(mail).await;
    })
    .await;
}

/// Requests that name many different things are answered at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn requests_with_many_names_are_answered_soon() {
    on_the_real_program(8, async |mail| {
        collections::many_names_are_answered_soon(mail).await;
    })
    .await;
}

/// Address books and calendars far larger than what one request may hold are deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn large_collections_are_deleted() {
    on_the_real_program(12, async |mail| {
        collections::large_ones_are_deleted(mail).await;
    })
    .await;
}

/// And they are copied and moved, within a mailbox and to another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn large_collections_are_copied_and_moved() {
    on_the_real_program(14, async |mail| {
        collections::large_ones_are_copied_and_moved(mail).await;
    })
    .await;
}

/// A crash while one is moved or deleted loses nothing, and the rest can be done afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn what_a_crash_interrupts_loses_nothing() {
    on_the_real_program(14, async |mail| {
        collections::a_crash_in_between_loses_nothing(mail).await;
    })
    .await;
}

/// Apart, as it changes the settings: a restored disk's queue (design §7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn a_restored_queue_is_cancelled_and_nobody_is_told() {
    queue::a_restored_queue_is_cancelled_in_silence().await;
}
