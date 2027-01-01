//! Only a question of a task in the background is open: the session is idle, and the person goes on.

use super::approvals::{outlived, turn_ends};
use super::*;

const PROMPT: &str = "session/prompt";

/// The question is open, as a dialog or behind what the person writes.
async fn idle(is_dialog: bool) -> Chat {
    let mut chat = outlived(true).await;
    turn_ends(&mut chat).await;
    if !is_dialog {
        chat.harness.app.put_prompt_aside();
    }
    assert_eq!(chat.dialog().is_some(), is_dialog);
    chat
}

impl Chat {
    async fn presses_with_ctrl(&mut self, letter: char) {
        self.harness.app.on_key(KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL)).await;
        self.steps().await;
    }
}

#[tokio::test]
async fn the_person_writes_on_while_a_question_of_a_task_is_open() {
    for is_dialog in [true, false] {
        let mut chat = idle(is_dialog).await;
        chat.types("go on", false).await;
        assert_eq!(chat.harness.app.composer.text(), "go on");
        assert!(chat.dialog().is_none());
        // With text in the box the person opens the question, and the text stays.
        chat.presses_with_ctrl('o').await;
        assert!(chat.dialog().is_some(), "{is_dialog}");
        chat.prompt().unwrap().was_long_ago();
        chat.types(" now", false).await;
        for _ in 0..2 {
            chat.last_key_was(2_000);
            chat.presses(KeyCode::Enter).await;
        }
        assert_eq!(chat.harness.app.composer.text(), "");
        assert_eq!(chat.engine_was_asked(PROMPT).len(), 2, "a turn of its own");
        assert_eq!(chat.engine_was_asked(PROMPT)[1]["text"], "go on now");
        assert!(chat.engine_was_asked("session/steer").is_empty());
        // The question is still there.
        assert!(chat.harness.app.state.prompt.is_some());
        chat.presses_with_ctrl('o').await;
        chat.decides(KeyCode::Char('y')).await;
        assert_eq!(chat.answer().await["allow"], true);
    }
}

#[tokio::test]
async fn commands_that_need_an_idle_session_work() {
    let mut chat = idle(false).await;
    chat.harness.app.submit_programmatic("prepare this project".into()).await;
    chat.harness.settle_wire().await;
    assert_eq!(chat.engine_was_asked(PROMPT).len(), 2);
    let mut chat = idle(false).await;
    chat.harness.app.promote_aside("and this?".into()).await;
    chat.harness.settle_wire().await;
    assert_eq!(chat.engine_was_asked(PROMPT).len(), 2);
    let chat = idle(false).await;
    assert!(!chat.harness.app.state.is_busy());
}

#[tokio::test]
async fn keys_that_stop_a_turn_stop_no_later_one() {
    for is_dialog in [true, false] {
        let mut chat = idle(is_dialog).await;
        chat.inspect_dialog();
        for _ in 0..2 {
            chat.presses_with_ctrl('c').await;
        }
        assert!(chat.harness.app.state.should_quit, "{is_dialog}");
        assert!(chat.engine_was_asked("session/interrupt").is_empty());
    }
    let mut chat = idle(false).await;
    for _ in 0..2 {
        chat.presses(KeyCode::Esc).await;
    }
    chat.harness.app.interrupt();
    chat.harness.settle_wire().await;
    assert!(chat.engine_was_asked("session/interrupt").is_empty());
    assert!(!chat.harness.app.state.interrupting);
    assert!(chat.harness.app.state.prompt.is_some());
}

#[tokio::test]
async fn ctrl_c_over_the_dialog_takes_back_the_letter_before_it() {
    let mut chat = idle(true).await;
    chat.inspect_dialog();
    chat.prompt().unwrap().time_stands_still();
    chat.last_key_was(900);
    chat.presses(KeyCode::Char('y')).await;
    chat.presses_with_ctrl('c').await;
    chat.prompt().expect("the question is still open").hold_is_over();
    chat.steps().await;
    assert!(chat.decision().await.is_none());
    assert!(chat.harness.app.state.prompt.is_some());
}

impl Chat {
    fn inspect_dialog(&self) {
        self.dialog();
        self.prompt().inspect(|open| open.was_long_ago());
    }
}
