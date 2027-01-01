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
    razor_base = 324, 100, 600, 30;
    razor_mul = 319, 120, 500, 28;
    rfp_mul = 59, 40, 160, 8;
    nmp_off = 133, 0, 500, 25;
    nmp_depth = 24, 5, 40, 3;
    nmp_eval_div = 213, 100, 400, 18;
    probcut = 195, 100, 400, 20;
    probcut_imp = 66, 0, 120, 8;
    small_probcut = 395, 200, 1000, 45;
    hind_up = 16, -100, 80, 10;
    hind_down = 167, 40, 400, 20;
    fut_base = 82, 20, 320, 18;
    fut_mul = 102, 50, 200, 10;
    hist_prune = 5299, 1500, 8000, 450;
    see_quiet = 27, 8, 60, 3;
    see_noisy = 198, 60, 300, 15;
    capfut_base = 225, 80, 450, 25;
    capfut_mul = 265, 100, 400, 22;
    se_margin = 53, 16, 96, 5;
    se_double = 26, 5, 60, 4;
    se_triple = 114, 40, 250, 12;
    lmr_base = 815, 300, 1300, 60;
    lmr_div = 236, 150, 350, 10;
    lmr_off = 306, -400, 1000, 70;
    lmr_ttpv = 807, 0, 2000, 100;
    lmr_cut = 1988, 500, 3500, 150;
    lmr_ttcap = 1038, 0, 2000, 100;
    lmr_imp = 400, 0, 1500, 80;
    lmr_cutoff = 854, 0, 2000, 100;
    lmr_check = 946, 0, 2000, 100;
    lmr_noisy = 866, 0, 2000, 90;
    lmr_hist = 186, 96, 400, 14;
    prune_hist = 225, 100, 450, 16;
    lmr_tt_low = 215, 0, 1200, 70;
    lmr_tt_shallow = 216, 0, 1000, 70;
    lmr_pv_high = 298, 0, 1600, 70;
    lmr_pv_deep = 271, 0, 1600, 70;
    lmr_no_move = 497, 0, 2500, 70;
    lmr_behind = 15, 0, 128, 7;
    full_reduce = 2773, 1500, 7000, 300;
    deeper = 55, 10, 120, 8;
    qs_fut = 239, 80, 400, 20;
    refuted_mul = 513, 0, 1200, 60;
    capture_mul = 501, 0, 1200, 60;
    bonus_mul = 188, 80, 300, 14;
    bonus_max = 1611, 800, 3000, 130;
    qs_moves = 3, 1, 8, 1;
    nmp_base = 6592, 2500, 8000, 300;
    rfp_depth = 18, 6, 24, 1;
    raise_cut = 3, 1, 3, 1;
    lmr_gain = 223, 0, 800, 40;
    lmr_pv = 639, 0, 1600, 80;
    lmr_window = 538, 0, 1500, 70;
    lmr_all = 278, 0, 800, 40;
    lmr_forced = 531, 0, 1200, 60;
    se_trust = 54, 0, 160, 10;
    ldse_margin = 22, 0, 200, 12;
    pc_step = 316, 120, 700, 30;
    optimism = 129, 0, 300, 15;
    nmp_near = 73, 0, 200, 12;
    eval_base = 757, 500, 1100, 25;
    eval_mat = 21, 0, 72, 4;
    opt_half = 262, 100, 500, 20;
    corr_pawn = 83, 0, 220, 11;
    corr_minor = 56, 0, 200, 10;
    corr_non_pawn = 80, 0, 220, 11;
    corr_cont = 56, 0, 200, 10;
    corr_rate = 15, 4, 40, 2;
    order_main = 118, 0, 300, 14;
    order_pawn = 119, 0, 300, 14;
    order_cont1 = 133, 0, 300, 14;
    order_cont2 = 129, 0, 300, 14;
    order_cont4 = 70, 0, 200, 10;
    order_cont6 = 72, 0, 200, 10;
    order_danger = 11, 0, 40, 2;
    order_check = 8970, 0, 24000, 1100;
    order_gain = 17, 4, 40, 2;
    good_div = 37, 15, 100, 4;
    qs_see = 54, 0, 200, 10;
    cont_far = 491, 0, 1200, 60;
    malus_mul = 1083, 300, 2000, 80;
    low_mul = 920, 0, 2400, 110;
    prior_main = 580, 0, 1200, 60;
    swing_mul = 7, 1, 14, 1;
    tt_bonus = 116, 20, 260, 12;
    lmr_corr = 6, 0, 16, 1;
    shallower = 16, 0, 40, 3;
    contempt_eval = 100, 0, 400, 25;
}
