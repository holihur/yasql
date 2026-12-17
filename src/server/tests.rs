use super::*;
use super::conn::AckGate;

#[test]
fn deferred_ack_gate_waits_for_pending_ack_release() {
    let gate = Arc::new(AckGate::new());
    gate.wait_idle();
    let hold = gate.hold();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate2 = gate.clone();
    let done2 = done.clone();
    let h = thread::spawn(move || {
        gate2.wait_idle();
        done2.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    thread::sleep(std::time::Duration::from_millis(20));
    assert!(!done.load(std::sync::atomic::Ordering::SeqCst));
    drop(hold);
    h.join().unwrap();
    assert!(done.load(std::sync::atomic::Ordering::SeqCst));
    gate.wait_idle();
}
