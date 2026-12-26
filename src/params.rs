//! Tunable search constants: `name = default, min, max, step`.
//! Normal builds compile them in; `--features tune` turns them into UCI options.
macro_rules! params {
    ($($name:ident = $v:expr, $min:expr, $max:expr, $step:expr;)*) => {
        #[cfg(not(feature = "tune"))]
        mod store { $(#[inline(always)] pub fn $name() -> i32 { $v })* }

        #[cfg(feature = "tune")]
        mod store {
            use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
            #[allow(non_upper_case_globals)]
            pub mod cell { use super::AtomicI32; $(pub static $name: AtomicI32 = AtomicI32::new($v);)* }
            $(#[inline(always)] pub fn $name() -> i32 { cell::$name.load(Relaxed) })*
            pub fn set(name: &str, value: i32) -> bool {
                $(if name == stringify!($name) { cell::$name.store(value.clamp($min, $max), Relaxed); return true; })*
                false
            }
        }
        pub use store::*;

        /// (name, default, min, max, tuning step)
        pub const LIST: &[(&str, i32, i32, i32, i32)] = &[$((stringify!($name), $v, $min, $max, $step)),*];
    };
}

params! {
    asp_delta = 14, 5, 30, 2;
    razor_base = 300, 100, 600, 30;
    razor_mul = 280, 120, 500, 28;
    rfp_mul = 90, 40, 160, 8;
    nmp_off = 160, 0, 500, 25;
    nmp_depth = 18, 5, 40, 3;
    nmp_eval_div = 200, 100, 400, 18;
    probcut = 220, 100, 400, 20;
    probcut_imp = 60, 0, 120, 8;
    small_probcut = 404, 200, 1000, 45;
    hind_up = 0, -100, 80, 10;
    hind_down = 166, 40, 400, 20;
    fut_base = 140, 20, 320, 18;
    fut_mul = 110, 50, 200, 10;
    hist_prune = 4200, 1500, 8000, 450;
    see_quiet = 26, 8, 60, 3;
    see_noisy = 165, 60, 300, 15;
    capfut_base = 250, 80, 450, 25;
    capfut_mul = 230, 100, 400, 22;
    se_margin = 48, 16, 96, 5;
    se_double = 24, 5, 60, 4;
    se_triple = 120, 40, 250, 12;
    lmr_base = 768, 300, 1300, 60;
    lmr_div = 225, 150, 350, 10;
    lmr_off = 300, -400, 1000, 70;
    lmr_ttpv = 900, 0, 2000, 100;
    lmr_cut = 1900, 500, 3500, 150;
    lmr_ttcap = 900, 0, 2000, 100;
    lmr_imp = 400, 0, 1500, 80;
    lmr_cutoff = 900, 0, 2000, 100;
    lmr_check = 900, 0, 2000, 100;
    lmr_noisy = 700, 0, 2000, 90;
    lmr_hist = 192, 96, 400, 14;
    prune_hist = 224, 100, 450, 16;
    lmr_tt_low = 230, 0, 1200, 70;
    lmr_tt_shallow = 165, 0, 1000, 70;
    lmr_pv_high = 300, 0, 1600, 70;
    lmr_pv_deep = 300, 0, 1600, 70;
    lmr_no_move = 500, 0, 2500, 70;
    lmr_behind = 24, 0, 128, 7;
    full_reduce = 3500, 1500, 7000, 300;
    deeper = 50, 10, 120, 8;
    qs_fut = 220, 80, 400, 20;
    refuted_mul = 512, 0, 1200, 60;
    capture_mul = 512, 0, 1200, 60;
    bonus_mul = 170, 80, 300, 14;
    bonus_max = 1700, 800, 3000, 130;
    qs_moves = 3, 1, 8, 1;
    nmp_base = 4096, 2500, 8000, 300;
    rfp_depth = 18, 6, 24, 1;
    raise_cut = 3, 1, 3, 1;
    lmr_gain = 256, 0, 800, 40;
    lmr_pv = 640, 0, 1600, 80;
    lmr_window = 512, 0, 1500, 70;
    lmr_all = 268, 0, 800, 40;
    lmr_forced = 512, 0, 1200, 60;
    se_trust = 48, 0, 160, 10;
    ldse_margin = 25, 0, 200, 12;
    pc_step = 300, 120, 700, 30;
    optimism = 120, 0, 300, 15;
    nmp_near = 57, 0, 200, 12;
}
