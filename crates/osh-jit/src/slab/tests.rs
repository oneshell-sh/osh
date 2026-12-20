use super::*;

#[test]
fn slab_math_and_patch_bounds_reject_overflow_under_miri() {
    assert_eq!(align_up(0, 16), Ok(0));
    assert_eq!(align_up(1, 16), Ok(16));
    assert!(align_up(usize::MAX, 16).is_err());

    assert_eq!(apply_addend(100, -40), Ok(60));
    assert!(apply_addend(10, -20).is_err());
    assert!(apply_addend(usize::MAX, 1).is_err());

    assert_eq!(pc_rel_disp32(0x1008, 0x1004, "test"), Ok(4));
    assert_eq!(pc_rel_disp32(0x1000, 0x1004, "test"), Ok(-4));
    assert!(pc_rel_disp32(usize::MAX, 0, "test").is_err());

    let mut buf = [0u8; 64];
    let patcher = SlabPatcher::new(buf.as_mut_ptr(), 0, 16, 64, 16, None);
    assert!(patcher.checked_patch_addr(12, 4, "X86PcRel32").is_ok());
    assert!(patcher.checked_patch_addr(13, 4, "X86PcRel32").is_err());
    assert!(
        patcher
            .checked_patch_addr(usize::MAX, 4, "X86PcRel32")
            .is_err()
    );
}
