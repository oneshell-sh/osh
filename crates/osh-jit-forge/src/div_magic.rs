//! Granlund-Montgomery signed 64-bit integer division by constant strength reduction.
//!
//! Computes multiplier `magic`, post-multiply arithmetic right shift `shift`, and signed
//! add/subtract adjustment `add_sign` for any non-trivial `i64` divisor (`|d| >= 2`,
//! `d != i64::MIN`, and `|d|` not a power of two), following Hacker's Delight (2nd ed.,
//! Sections 10-4 and 10-5).

use forge_ir::{BinaryOp, IntCC, Type, UnaryOp, Value};

use crate::abi::JitExitCode;
use crate::lower::Lowerer;

/// Parameters for evaluating `lhs / d` without a hardware `idiv` instruction:
///
/// ```text
/// q = smulhi(lhs, magic)
/// match add_sign {
///     1  => q = q.wrapping_add(lhs),
///     -1 => q = q.wrapping_sub(lhs),
///     _  => {}
/// }
/// q >>= shift;                      // arithmetic shift right
/// q = q.wrapping_add(((q as u64) >> 63) as i64);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SignedDivMagic {
    /// Wrapped 64-bit signed high-multiply constant.
    pub magic: i64,
    /// Arithmetic right shift applied after the optional `add_sign` adjustment (`0..=62`).
    pub shift: u32,
    /// Post-`smulhi` correction: `1` adds `lhs`, `-1` subtracts `lhs`, `0` does nothing.
    pub add_sign: i8,
}

/// Computes the Granlund-Montgomery signed 64-bit division magic tuple for `d`.
///
/// Returns `None` when `d` is `0`, `1`, `-1`, `i64::MIN`, or a signed power of two (`±2^k`),
/// because callers handle those cases directly with cheaper sequences.
pub(crate) fn compute_signed_div_magic(d: i64) -> Option<SignedDivMagic> {
    if d == 0 || d == 1 || d == -1 || d == i64::MIN {
        return None;
    }
    let ad = d.unsigned_abs();
    if ad.is_power_of_two() {
        return None;
    }

    let ad128 = u128::from(ad);
    let two63: u128 = 1u128 << 63;
    let t = two63 + u128::from(d < 0);
    let anc = t - 1 - (t % ad128);

    let mut p: u32 = 63;
    let mut q1 = two63 / anc;
    let mut r1 = two63 - q1 * anc;
    let mut q2 = two63 / ad128;
    let mut r2 = two63 - q2 * ad128;

    loop {
        p += 1;
        q1 <<= 1;
        r1 <<= 1;
        if r1 >= anc {
            q1 += 1;
            r1 -= anc;
        }
        q2 <<= 1;
        r2 <<= 1;
        if r2 >= ad128 {
            q2 += 1;
            r2 -= ad128;
        }
        let delta = ad128 - r2;
        if !(q1 < delta || (q1 == delta && r1 == 0)) {
            break;
        }
    }

    debug_assert!((64..=126).contains(&p), "unexpected shift p={p} for d={d}");
    debug_assert!(
        q2 < u128::from(u64::MAX),
        "magic overflow for d={d}: {}",
        q2 + 1
    );

    let magic_u = (q2 + 1) as u64;
    let (magic, add_sign) = if d > 0 {
        let m = magic_u as i64;
        (m, i8::from(m < 0))
    } else {
        let m = 0u64.wrapping_sub(magic_u) as i64;
        (m, -i8::from(m > 0))
    };

    Some(SignedDivMagic {
        magic,
        shift: p - 64,
        add_sign,
    })
}

impl Lowerer<'_, '_> {
    /// Lowers `lhs / d` for a compile-time constant `d != 1` without emitting `BinaryOp::Sdiv`.
    pub(crate) fn lower_idiv_const(&mut self, lhs_val: Value, d: i64) -> Value {
        match d {
            0 => {
                let always = self.builder.iconst(Type::I8, 1);
                self.emit_cold_guard(always, 0, JitExitCode::DeoptRuntimeError);
                self.c64(0)
            }
            -1 => {
                let is_min = self.builder.icmp_imm(IntCC::Eq, lhs_val, i64::MIN);
                self.emit_cold_guard(is_min, 0, JitExitCode::DeoptIntOverflow);
                self.builder.unary(UnaryOp::Ineg, Type::I64, lhs_val)
            }
            i64::MIN => {
                let is_min = self.builder.icmp_imm(IntCC::Eq, lhs_val, i64::MIN);
                self.builder.int_cast(is_min, Type::I64, false)
            }
            _ if d.unsigned_abs().is_power_of_two() => {
                let k = i64::from(d.unsigned_abs().trailing_zeros());
                debug_assert!((1..=62).contains(&k));
                let c63 = self.c64(63);
                let sign = self.builder.binary(BinaryOp::Sshr, lhs_val, c63);
                let c_bias = self.c64(64 - k);
                let bias = self.builder.binary(BinaryOp::Ushr, sign, c_bias);
                let biased = self.builder.iadd(lhs_val, bias);
                let ck = self.c64(k);
                let q = self.builder.binary(BinaryOp::Sshr, biased, ck);
                if d < 0 {
                    self.builder.unary(UnaryOp::Ineg, Type::I64, q)
                } else {
                    q
                }
            }
            _ => {
                let magic = compute_signed_div_magic(d)
                    .expect("non-trivial constant divisor has Granlund-Montgomery magic");
                let m = self.c64(magic.magic);
                let mut q = self.builder.binary(BinaryOp::Smulhi, lhs_val, m);
                match magic.add_sign {
                    1 => q = self.builder.iadd(q, lhs_val),
                    -1 => q = self.builder.isub(q, lhs_val),
                    _ => {}
                }
                if magic.shift > 0 {
                    let sh = self.c64(i64::from(magic.shift));
                    q = self.builder.binary(BinaryOp::Sshr, q, sh);
                }
                let c63 = self.c64(63);
                let sign_bit = self.builder.binary(BinaryOp::Ushr, q, c63);
                self.builder.iadd(q, sign_bit)
            }
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use forge_ir::InstData;
    use osh_core::{DialectId, Interner, SourceId, Span};
    use osh_mir::{LocalSlotMeta, MirBuilder, MirFuncId, MirTy};

    use super::*;
    use crate::{
        ForgeJitBackend, JitBackend, JitExecCtx, JitOptTier, RuntimeHelpers, lower_mir_to_forge,
    };

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn next_i64(&mut self) -> i64 {
            self.next_u64() as i64
        }
    }

    fn eval_magic(lhs: i64, m: SignedDivMagic) -> i64 {
        let mut q = ((i128::from(lhs) * i128::from(m.magic)) >> 64) as i64;
        match m.add_sign {
            1 => q = q.wrapping_add(lhs),
            -1 => q = q.wrapping_sub(lhs),
            _ => {}
        }
        if m.shift > 0 {
            q >>= m.shift;
        }
        q.wrapping_add(((q as u64) >> 63) as i64)
    }

    fn edge_lhs_values() -> [i64; 15] {
        [
            i64::MIN,
            i64::MIN + 1,
            i64::MIN / 2,
            -(1 << 62),
            -(1 << 62) + 1,
            -1_000_003,
            -10,
            -1,
            0,
            1,
            10,
            1_000_003,
            (1 << 62) - 1,
            1 << 62,
            i64::MAX,
        ]
    }

    #[test]
    fn compute_magic_returns_none_for_special_divisors() {
        for d in [
            0,
            1,
            -1,
            i64::MIN,
            2,
            -2,
            4,
            -4,
            64,
            -64,
            1 << 62,
            -(1 << 62),
        ] {
            assert_eq!(compute_signed_div_magic(d), None, "expected None for d={d}");
        }
    }

    #[test]
    fn compute_magic_matches_checked_div_and_rem_across_edges_and_rng() {
        let mut rng = SplitMix64(0x5eed_c0de_1234_5678);
        let mut divisors = vec![
            3,
            -3,
            5,
            -5,
            6,
            -6,
            7,
            -7,
            9,
            -9,
            10,
            -10,
            11,
            -11,
            12,
            -12,
            13,
            -13,
            17,
            -17,
            25,
            -25,
            100,
            -100,
            1_000_003,
            -1_000_003,
            (1 << 31) - 1,
            -((1 << 31) - 1),
            (1 << 62) - 1,
            -((1 << 62) - 1),
            (1 << 62) + 1,
            -((1 << 62) + 1),
            i64::MAX - 1,
            -(i64::MAX - 1),
            i64::MAX,
            -i64::MAX,
        ];
        for _ in 0..512 {
            let d = rng.next_i64();
            if d != 0 && d != 1 && d != -1 && d != i64::MIN && !d.unsigned_abs().is_power_of_two() {
                divisors.push(d);
            }
        }

        let mut saw_add_pos = false;
        let mut saw_add_neg = false;
        let mut saw_add_zero = false;
        let edges = edge_lhs_values();

        for d in divisors {
            let magic = compute_signed_div_magic(d).expect("valid non-trivial divisor");
            match magic.add_sign {
                1 => saw_add_pos = true,
                -1 => saw_add_neg = true,
                0 => saw_add_zero = true,
                other => panic!("unexpected add_sign {other} for d={d}"),
            }
            for &lhs in &edges {
                let got_q = eval_magic(lhs, magic);
                assert_eq!(Some(got_q), lhs.checked_div(d), "lhs={lhs} d={d} {magic:?}");
                let got_r = lhs.wrapping_sub(got_q.wrapping_mul(d));
                assert_eq!(Some(got_r), lhs.checked_rem(d), "rem lhs={lhs} d={d}");
            }
            for _ in 0..16 {
                let lhs = rng.next_i64();
                let got_q = eval_magic(lhs, magic);
                assert_eq!(Some(got_q), lhs.checked_div(d), "lhs={lhs} d={d} {magic:?}");
                let got_r = lhs.wrapping_sub(got_q.wrapping_mul(d));
                assert_eq!(Some(got_r), lhs.checked_rem(d), "rem lhs={lhs} d={d}");
            }
        }

        assert!(saw_add_pos && saw_add_neg && saw_add_zero);
    }

    fn count_sdiv_insts(mir: &osh_mir::MirFunction) -> usize {
        let (module, func_id) =
            lower_mir_to_forge(mir, &RuntimeHelpers::new()).expect("lower MIR to Forge");
        let func = module.body(func_id).expect("defined function body");
        func.insts
            .iter()
            .filter(|inst| {
                matches!(
                    inst,
                    InstData::Binary {
                        op: BinaryOp::Sdiv,
                        ..
                    }
                )
            })
            .count()
    }

    #[test]
    fn jit_slab_const_idiv_and_rem_match_checked_ops_without_sdiv() {
        let divisors = [
            0,
            1,
            -1,
            2,
            -2,
            3,
            -3,
            4,
            -4,
            7,
            -7,
            10,
            -10,
            11,
            -11,
            64,
            -64,
            1_000_003,
            -1_000_003,
            1 << 62,
            -(1 << 62),
            i64::MIN,
            i64::MAX,
        ];
        let mut rng = SplitMix64(0xcafe_babe_dead_beef);
        let mut lhs_samples = edge_lhs_values().to_vec();
        for _ in 0..32 {
            lhs_samples.push(rng.next_i64());
        }

        let mut backend = ForgeJitBackend::new().expect("host ISA");
        let span = Span::new(SourceId(0), 0, 1);

        for (idx, &d) in divisors.iter().enumerate() {
            let mut interner = Interner::new();
            let mut b = MirBuilder::new(None, DialectId::Zsh);
            let slot_lhs = b.add_local(LocalSlotMeta {
                name: interner.intern_str("lhs"),
                speculated_ty: MirTy::Int64,
                escapes_to_dynamic: false,
            });
            let slot_q = b.add_local(LocalSlotMeta {
                name: interner.intern_str("q"),
                speculated_ty: MirTy::Int64,
                escapes_to_dynamic: false,
            });
            let slot_r = b.add_local(LocalSlotMeta {
                name: interner.intern_str("r"),
                speculated_ty: MirTy::Int64,
                escapes_to_dynamic: false,
            });

            let entry = b.create_block();
            b.switch_to_block(entry);
            let lhs = b.load_local_int(slot_lhs, span);
            let rhs = b.const_int(d, span);
            let q = b.idiv(lhs, rhs, span);
            let prod = b.imul(q, rhs, span);
            let r = b.isub(lhs, prod, span);
            b.store_local_int(slot_q, q, span);
            b.store_local_int(slot_r, r, span);
            let status = b.int_to_status(q, span);
            b.ret(status);

            let mir = b.build_verified().expect("valid const idiv MIR");
            assert_eq!(count_sdiv_insts(&mir), 0, "unexpected Sdiv for d={d}");

            for tier in [JitOptTier::FastOsr, JitOptTier::Optimizing] {
                let compiled = backend
                    .compile_function(MirFuncId(1000 + idx as u32), &mir, tier)
                    .expect("compile const idiv");

                for &lhs in &lhs_samples {
                    let mut slots = [lhs as u64, 0u64, 0u64];
                    let mut ctx = JitExecCtx {
                        local_slots_ptr: slots.as_mut_ptr(),
                        last_status: -1,
                        ..JitExecCtx::default()
                    };
                    // SAFETY: `slots` supplies all 3 local slots required by `compiled`.
                    let exit = unsafe { compiled.invoke(&mut ctx) };
                    if d == 0 {
                        assert_eq!(
                            exit,
                            JitExitCode::DeoptRuntimeError,
                            "tier={tier:?} lhs={lhs} d={d}"
                        );
                    } else if d == -1 && lhs == i64::MIN {
                        assert_eq!(
                            exit,
                            JitExitCode::DeoptIntOverflow,
                            "tier={tier:?} lhs={lhs} d={d}"
                        );
                    } else {
                        assert_eq!(
                            exit,
                            JitExitCode::Completed,
                            "tier={tier:?} lhs={lhs} d={d}"
                        );
                        let got_q = slots[1] as i64;
                        let got_r = slots[2] as i64;
                        assert_eq!(
                            Some(got_q),
                            lhs.checked_div(d),
                            "tier={tier:?} lhs={lhs} d={d}"
                        );
                        assert_eq!(
                            Some(got_r),
                            lhs.checked_rem(d),
                            "tier={tier:?} rem lhs={lhs} d={d}"
                        );
                        assert_eq!(ctx.last_status, i32::from(got_q == 0));
                    }
                }
            }
        }
    }
}
