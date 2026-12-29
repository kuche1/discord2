//! The proof of work puzzle: find a nonce whose Argon2id hash, salted with
//! the server's challenge, falls below a target. Argon2id needs
//! `memory_kib` of memory per attempt, so graphics cards (many cores, little
//! memory each) are not much faster at it than a laptop's processor.
//!
//! Shared by the server, which checks one attempt, and the browser, which
//! makes many: built as WebAssembly into `static/pow.wasm` by `build-wasm.sh`.

use argon2::{Algorithm, Argon2, Block, Params, Version};

/// The target for an average of `attempts` attempts: a hash's first 8
/// bytes must be below it.
pub fn target(attempts: u64) -> u64 {
    u64::MAX / attempts.max(1)
}

/// Makes attempts; keeps its memory between them.
pub struct Solver {
    argon2: Argon2<'static>,
    blocks: Vec<Block>,
}

impl Solver {
    /// None if `memory_kib` is out of Argon2's range.
    pub fn new(memory_kib: u32) -> Option<Solver> {
        let params = Params::new(memory_kib, 1, 1, Some(32)).ok()?;
        let blocks = vec![Block::default(); params.block_count()];
        Some(Solver {
            argon2: Argon2::new(Algorithm::Argon2id, Version::V0x13, params),
            blocks,
        })
    }

    /// Whether `nonce` solves `challenge` for `target`.
    pub fn attempt(&mut self, challenge: &[u8], nonce: u64, target: u64) -> bool {
        let mut hash = [0u8; 32];
        if self
            .argon2
            .hash_password_into_with_memory(&nonce.to_le_bytes(), challenge, &mut hash, &mut self.blocks)
            .is_err()
        {
            return false; // e.g. a challenge too short to be a salt
        }
        u64::from_be_bytes(hash[..8].try_into().unwrap()) < target
    }
}

/// The browser's interface: write the challenge at `input()`, then call
/// `solve` repeatedly with growing nonces.
#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use core::cell::RefCell;

    struct State {
        input: [u8; 256],
        solver: Option<(u32, Solver)>,
    }

    struct Global(RefCell<State>);
    unsafe impl Sync for Global {} // WebAssembly here is single-threaded

    static STATE: Global = Global(RefCell::new(State {
        input: [0; 256],
        solver: None,
    }));

    /// Where to write the challenge (up to 256 bytes).
    #[unsafe(no_mangle)]
    pub extern "C" fn input() -> *mut u8 {
        STATE.0.borrow_mut().input.as_mut_ptr()
    }

    /// Tries `count` nonces, `start`, `start + step`, ...; returns the first
    /// that solves the challenge (the first `len` bytes at `input()`), or
    /// u64::MAX if none does.
    #[unsafe(no_mangle)]
    pub extern "C" fn solve(len: u32, memory_kib: u32, target: u64, start: u64, step: u64, count: u32) -> u64 {
        let mut state = STATE.0.borrow_mut();
        let state = &mut *state;
        if state.solver.as_ref().map(|(m, _)| *m) != Some(memory_kib) {
            match Solver::new(memory_kib) {
                Some(solver) => state.solver = Some((memory_kib, solver)),
                None => return u64::MAX,
            }
        }
        let solver = &mut state.solver.as_mut().unwrap().1;
        let challenge = &state.input[..(len as usize).min(256)];
        let mut nonce = start;
        for _ in 0..count {
            if solver.attempt(challenge, nonce, target) {
                return nonce;
            }
            nonce = nonce.wrapping_add(step);
        }
        u64::MAX
    }
}
