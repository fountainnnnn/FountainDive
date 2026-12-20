use std::{
    sync::{Condvar, Mutex},
    time::Duration,
};
#[derive(Default)]
pub struct Signal {
    pending: Mutex<bool>,
    ready: Condvar,
}
impl Signal {
    pub fn notify(&self) {
        *self.pending.lock().unwrap() = true;
        self.ready.notify_one();
    }
    pub fn wait(&self, timeout: Option<Duration>) -> bool {
        let guard = self.pending.lock().unwrap();
        let mut ready = match timeout {
            None => self.ready.wait_while(guard, |pending| !*pending).unwrap(),
            Some(time) => {
                self.ready
                    .wait_timeout_while(guard, time, |pending| !*pending)
                    .unwrap()
                    .0
            }
        };
        std::mem::take(&mut *ready)
    }
}
