//! Where a run can fail on this machine: every read, write and removal of its own files passes
//! [`step`] first, so that a test can make each fail in turn, or end the run there as a kill
//! would. Outside tests it does nothing.

/// About to do `what`.
#[cfg(not(test))]
#[inline(always)]
pub fn step(_what: &'static str) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub fn step(what: &'static str) -> std::io::Result<()> {
    // Out of its place while it runs: it may panic, which is how a test kills a run.
    let hook = HOOK.with(|h| h.borrow_mut().take());
    let Some(mut hook) = hook else { return Ok(()) };
    let answer = hook(what);
    HOOK.with(|h| *h.borrow_mut() = Some(hook));
    answer
}

#[cfg(test)]
pub type Hook = Box<dyn FnMut(&'static str) -> std::io::Result<()>>;

#[cfg(test)]
thread_local! {
    /// Each test has a thread, and its runs stay on it.
    pub static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}
