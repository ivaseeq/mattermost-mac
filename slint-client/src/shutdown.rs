//! A single drain for normal event-loop return and native application quit.
use super::Postroom;
use std::cell::Cell;
use tokio::task::JoinError;

type Finish = Box<dyn FnOnce(&Postroom) -> Result<(), JoinError>>;

#[derive(Default)]
pub(super) struct Shutdown {
    finish: Cell<Option<Finish>>,
    error: Cell<Option<JoinError>>,
}

impl Shutdown {
    pub(super) fn install(
        &self,
        finish: impl FnOnce(&Postroom) -> Result<(), JoinError> + 'static,
    ) {
        self.finish.set(Some(Box::new(finish)));
    }

    pub(super) fn finish(&self, window: &Postroom) {
        // Take before invoking. Closing a surface can dispatch more events.
        if let Some(finish) = self.finish.take() {
            self.error.set(finish(window).err());
        }
    }

    pub(super) fn result(&self) -> Result<(), JoinError> {
        self.error.take().map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn native_quit_and_normal_return_drain_the_same_work_once() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let stop = Rc::new(Shutdown::default());
        let count = Rc::new(Cell::new(0));
        let calls = count.clone();
        let nested = stop.clone();
        stop.install(move |window| {
            calls.set(calls.get() + 1);
            nested.finish(window);
            Ok(())
        });
        stop.finish(&ui);
        stop.finish(&ui);
        stop.result().unwrap();
        assert_eq!(count.get(), 1);
    }
}
