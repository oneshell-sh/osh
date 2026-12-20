//! Real-runtime trace conformance for `docs/tla/FdTableLifecycle.tla`.
//!
//! Drives the real `PrivateFdTable`, `SavedFdFrame`, `promote_private_fd`, `check_user_fd`,
//! and `close_private_handle` over `MockWorld` with `set_max_fds(Some(6))`, exercising:
//! 1. Saving an `O_CLOEXEC` user FD under tight FD ceiling, filling the table to 100% EMFILE,
//!    verifying `check_user_fd` hides private FDs, and restoring with ZERO fresh FD allocations.
//! 2. Reserving a closed restore slot (`4`) inside `SavedFdFrame`, allocating a private anchor
//!    which must skip reserved `4` and land on `5`, then restoring `4` cleanly.
//! 3. `get_cloexec` failure during `save_fd` aborting cleanly without leaking backup/reservation.
//! 4. Two-phase reservation: live `anchorFd` occupies FD `4`, command marks `4` in
//!    `pending_targets` (coexisting with `anchorFd = 4`!), then `save_fd(4)` atomically
//!    relocates `anchorFd` `4 -> 5` and promotes `4` into `restore_reservations`.

use osh_core::{DialectId, Fd, NulFreeBytes};
use osh_state::{PrivateFdKind, ShellState};
use osh_sys::{FdIo, MockWorld, OpenFlags};
use osh_vm::{SavedFdFrame, check_user_fd, close_private_handle, promote_private_fd};

fn open_set_json(world: &MockWorld) -> String {
    let mut fds: Vec<i32> = (0..6)
        .filter(|&n| world.is_fd_cloexec(Fd::new(n).expect("fd")).is_some())
        .collect();
    fds.sort_unstable();
    format!("{fds:?}")
}

fn cloexec_set_json(world: &MockWorld) -> String {
    let mut fds: Vec<i32> = (0..6)
        .filter(|&n| world.is_fd_cloexec(Fd::new(n).expect("fd")) == Some(true))
        .collect();
    fds.sort_unstable();
    format!("{fds:?}")
}

fn reserved_set_json(state: &ShellState) -> String {
    let fds: Vec<i32> = state
        .core
        .private_fds
        .restore_reserved_fds()
        .into_iter()
        .map(Fd::as_raw)
        .collect();
    format!("{fds:?}")
}

fn pending_set_json(state: &ShellState) -> String {
    let fds: Vec<i32> = state
        .core
        .private_fds
        .pending_target_fds()
        .into_iter()
        .map(Fd::as_raw)
        .collect();
    format!("{fds:?}")
}

fn base_init_json(state: &ShellState, world: &MockWorld) -> String {
    format!(
        r#"{{"state":{{"openFds":{},"cloexecFds":{},"anchorFd":-1,"backupFd":-1,"reservedFds":{},"pendingTargets":{},"frameTarget":-1,"frameOrigOpen":false,"frameOrigCloexec":false,"restoreNeededAlloc":false,"allocInPending":false,"cloexecMismatch":false,"userSawPrivate":false}}}}"#,
        open_set_json(world),
        cloexec_set_json(world),
        reserved_set_json(state),
        pending_set_json(state),
    )
}

#[test]
fn real_fd_table_lifecycle_trace_conforms_to_tla_spec() {
    // Trace 1: Save O_CLOEXEC FD 3 -> fill table to 100% EMFILE with anchor FD 5 ->
    // probe private FDs 4 & 5 -> restore FD 3 with ZERO spare FDs and verify O_CLOEXEC restored.
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    world.set_max_fds(Some(6));
    let fd3 = world
        .dup_high_cloexec(Fd::STDOUT, Fd::new(3).expect("3"))
        .expect("dup fd 3");
    assert_eq!(fd3.as_raw(), 3);
    assert_eq!(world.is_fd_cloexec(fd3), Some(true));

    let s0 = base_init_json(&state, &world);

    let mut frame = SavedFdFrame::new();
    frame
        .save_fd(&mut state, &mut world, fd3)
        .expect("save fd 3");
    world.set_cloexec(fd3, false).expect("clear cloexec fd 3");
    let backup_raw = (0..6)
        .find(|&n| state.core.private_fds.contains_fd(Fd::new(n).expect("fd")))
        .expect("backup fd");
    assert_eq!(backup_raw, 4);
    let s1 = format!(
        r#"{{"action":"EnterFrameOpen","params":[3],"state":{{"openFds":{},"cloexecFds":{},"backupFd":{backup_raw},"reservedFds":{},"pendingTargets":{},"frameTarget":3,"frameOrigOpen":true,"frameOrigCloexec":true,"allocInPending":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );

    let path = NulFreeBytes::new(b"/tla_anchor".to_vec()).expect("path");
    let raw_anchor = world
        .open_fd(&path, OpenFlags::WRITE_CREATE, 0o600)
        .expect("open anchor");
    let anchor = promote_private_fd(
        &mut state,
        &mut world,
        raw_anchor,
        PrivateFdKind::TempDirAnchor,
    )
    .expect("promote anchor");
    let anchor_raw = anchor.current().expect("live anchor").as_raw();
    assert_eq!(anchor_raw, 5);
    assert!(
        world
            .dup_high_cloexec(Fd::STDIN, Fd::new(0).expect("0"))
            .is_err(),
        "table must be at 100% EMFILE capacity before restore"
    );
    let s2 = format!(
        r#"{{"action":"AllocPrivateAnchor","state":{{"openFds":{},"cloexecFds":{},"anchorFd":{anchor_raw},"allocInPending":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
    );

    let saw_priv = check_user_fd(&state, Fd::new(anchor_raw).expect("anchor"));
    assert!(!saw_priv);
    assert!(!check_user_fd(&state, Fd::new(backup_raw).expect("backup")));
    let s3 = format!(
        r#"{{"action":"UserProbeFd","params":[{anchor_raw}],"state":{{"userSawPrivate":{saw_priv}}}}}"#
    );

    frame
        .restore(&mut state, &mut world)
        .expect("allocation-free restore under EMFILE");
    let restored_cloexec = world.is_fd_cloexec(fd3);
    assert_eq!(restored_cloexec, Some(true));
    assert_eq!(anchor.current().map(Fd::as_raw), Some(5));
    let mismatch = restored_cloexec != Some(true);
    let s4 = format!(
        r#"{{"action":"RestoreFrame","state":{{"openFds":{},"cloexecFds":{},"anchorFd":{anchor_raw},"backupFd":-1,"reservedFds":{},"pendingTargets":{},"frameTarget":-1,"frameOrigOpen":false,"frameOrigCloexec":false,"restoreNeededAlloc":false,"cloexecMismatch":{mismatch}}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );

    close_private_handle(&mut state, &mut world, &anchor);
    let s5 = format!(
        r#"{{"action":"ClosePrivateAnchor","state":{{"openFds":{},"cloexecFds":{},"anchorFd":-1}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
    );

    let trace1: Vec<&str> = vec![&s0, &s1, &s2, &s3, &s4, &s5];
    let bad1 = [
        r#"{"action":"RestoreFrame","state":{"openFds":[0,1,2,3,5],"cloexecFds":[5],"anchorFd":5,"backupFd":-1,"reservedFds":[],"frameTarget":-1,"frameOrigOpen":false,"frameOrigCloexec":false,"restoreNeededAlloc":false,"cloexecMismatch":true}}"#,
    ];
    super::check_spec("FdTableLifecycle", &trace1, 4, &bad1);

    // Trace 2: Reserve closed restore target FD 4, then allocate anchor -> skips 4 to land on 5.
    let fd4 = Fd::new(4).expect("4");
    let t0 = base_init_json(&state, &world);

    let mut frame2 = SavedFdFrame::new();
    frame2
        .save_fd(&mut state, &mut world, fd4)
        .expect("reserve closed fd 4");
    assert!(state.core.private_fds.is_restore_reserved(fd4));
    let t1 = format!(
        r#"{{"action":"EnterFrameClosed","params":[4],"state":{{"openFds":{},"cloexecFds":{},"reservedFds":{},"pendingTargets":{},"frameTarget":4,"frameOrigOpen":false,"frameOrigCloexec":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );

    let raw2 = world
        .open_fd(&path, OpenFlags::WRITE_CREATE, 0o600)
        .expect("open anchor 2");
    assert_eq!(raw2.as_raw(), 4, "OS opens lowest free slot 4");
    let anchor2 = promote_private_fd(&mut state, &mut world, raw2, PrivateFdKind::TempDirAnchor)
        .expect("promote past reserved fd 4");
    let anchor2_raw = anchor2.current().expect("live anchor2").as_raw();
    assert_eq!(anchor2_raw, 5);
    let t2 = format!(
        r#"{{"action":"AllocPrivateAnchor","state":{{"openFds":{},"cloexecFds":{},"anchorFd":{anchor2_raw},"allocInPending":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
    );

    frame2
        .restore(&mut state, &mut world)
        .expect("restore closed fd 4");
    assert!(!state.core.private_fds.is_restore_reserved(fd4));
    let t3 = format!(
        r#"{{"action":"RestoreFrame","state":{{"openFds":{},"cloexecFds":{},"anchorFd":{anchor2_raw},"reservedFds":{},"pendingTargets":{},"frameTarget":-1,"restoreNeededAlloc":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );

    close_private_handle(&mut state, &mut world, &anchor2);
    let trace2: Vec<&str> = vec![&t0, &t1, &t2, &t3];
    let bad2 = [
        r#"{"action":"AllocPrivateAnchor","state":{"openFds":[0,1,2,3,4],"cloexecFds":[3,4],"anchorFd":4}}"#,
    ];
    super::check_spec("FdTableLifecycle", &trace2, 2, &bad2);

    // Trace 3: `get_cloexec` failure during `SavedFdFrame::save_fd` aborts cleanly.
    let g0 = base_init_json(&state, &world);
    world.set_fail_get_cloexec(true);
    let mut frame3 = SavedFdFrame::new();
    assert!(frame3.save_fd(&mut state, &mut world, fd3).is_err());
    world.set_fail_get_cloexec(false);
    assert!(frame3.is_empty() && !state.core.private_fds.is_restore_reserved(fd3));
    let g1 = format!(
        r#"{{"action":"EnterFrameOpenGetCloexecErr","params":[3],"state":{{"openFds":{},"cloexecFds":{},"backupFd":-1,"reservedFds":{},"pendingTargets":{},"frameTarget":-1,"cloexecMismatch":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );
    let trace3: Vec<&str> = vec![&g0, &g1];
    let bad3 = [
        r#"{"action":"EnterFrameOpenGetCloexecErr","params":[3],"state":{"openFds":[0,1,2,3,4],"cloexecFds":[4],"backupFd":4,"reservedFds":[3],"frameTarget":3,"frameOrigOpen":true,"frameOrigCloexec":false,"cloexecMismatch":true}}"#,
    ];
    super::check_spec("FdTableLifecycle", &trace3, 1, &bad3);

    // Trace 4: Two-phase reservation starting with an OCCUPIED explicit target (anchorFd = 4).
    // `reserve_pending_target(4)` coexists with `anchorFd = 4`, then `save_fd(4)` relocates
    // `anchorFd` 4 -> 5 and promotes 4 into `restore_reservations` (`reservedFds = [4]`).
    let p0 = base_init_json(&state, &world);
    let raw4 = world
        .open_fd(&path, OpenFlags::WRITE_CREATE, 0o600)
        .expect("open anchor on 4");
    assert_eq!(raw4, fd4);
    let anchor4 = state
        .core
        .private_fds
        .register(PrivateFdKind::TempDirAnchor, raw4);
    assert_eq!(anchor4.current(), Some(fd4));
    let p1 = format!(
        r#"{{"action":"AllocPrivateAnchor","state":{{"openFds":{},"cloexecFds":{},"anchorFd":4,"reservedFds":{},"pendingTargets":{},"allocInPending":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );

    state.core.private_fds.reserve_pending_target(fd4);
    assert_eq!(state.core.private_fds.pending_target_fds(), vec![fd4]);
    assert!(state.core.private_fds.restore_reserved_fds().is_empty());
    let p2 = format!(
        r#"{{"action":"EnterPendingTarget","params":[4],"state":{{"anchorFd":4,"pendingTargets":{},"reservedFds":{}}}}}"#,
        pending_set_json(&state),
        reserved_set_json(&state),
    );

    let mut frame4 = SavedFdFrame::new();
    frame4
        .save_fd(&mut state, &mut world, fd4)
        .expect("save_fd relocates anchor 4->5 and promotes 4 to restore_reservations");
    assert_eq!(anchor4.current().map(Fd::as_raw), Some(5));
    assert_eq!(state.core.private_fds.restore_reserved_fds(), vec![fd4]);
    assert_eq!(state.core.private_fds.pending_target_fds(), vec![fd4]);
    let p3 = format!(
        r#"{{"action":"EnterFrameClosed","params":[4],"state":{{"openFds":{},"cloexecFds":{},"anchorFd":5,"reservedFds":{},"pendingTargets":{},"frameTarget":4,"frameOrigOpen":false,"frameOrigCloexec":false,"allocInPending":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );

    state.core.private_fds.release_pending_target(fd4);
    assert!(state.core.private_fds.pending_target_fds().is_empty());
    assert_eq!(state.core.private_fds.restore_reserved_fds(), vec![fd4]);
    let p4 = format!(
        r#"{{"action":"LeavePendingTarget","params":[4],"state":{{"pendingTargets":{},"reservedFds":{},"anchorFd":5}}}}"#,
        pending_set_json(&state),
        reserved_set_json(&state),
    );

    frame4
        .restore(&mut state, &mut world)
        .expect("restore fd4 cleanly");
    assert!(state.core.private_fds.restore_reserved_fds().is_empty());
    assert!(state.core.private_fds.pending_target_fds().is_empty());
    let p5 = format!(
        r#"{{"action":"RestoreFrame","state":{{"openFds":{},"cloexecFds":{},"anchorFd":5,"reservedFds":{},"pendingTargets":{},"frameTarget":-1,"restoreNeededAlloc":false}}}}"#,
        open_set_json(&world),
        cloexec_set_json(&world),
        reserved_set_json(&state),
        pending_set_json(&state),
    );
    close_private_handle(&mut state, &mut world, &anchor4);

    let trace4: Vec<&str> = vec![&p0, &p1, &p2, &p3, &p4, &p5];
    let bad4 = [
        r#"{"action":"EnterFrameClosed","params":[4],"state":{"openFds":[0,1,2,3,4],"cloexecFds":[3,4],"anchorFd":4,"reservedFds":[4],"pendingTargets":[4],"frameTarget":4,"frameOrigOpen":false,"frameOrigCloexec":false,"allocInPending":false}}"#,
    ];
    super::check_spec("FdTableLifecycle", &trace4, 3, &bad4);
    let bad4_leaked_pending = [
        r#"{"action":"LeavePendingTarget","params":[4],"state":{"pendingTargets":[4],"reservedFds":[4],"anchorFd":5}}"#,
    ];
    super::check_spec("FdTableLifecycle", &trace4, 4, &bad4_leaked_pending);
}
