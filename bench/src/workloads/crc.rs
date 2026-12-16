// Copyright 2026 Joseph Anthony Abbott III
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `crc32c`: the software CRC-32C on one thread, over 64 KiB buffers, which
//! stay in the CPU's level-2 cache, so the result measures the checksum
//! rather than memory bandwidth.

use std::hint::black_box;
use std::time::Instant;

use softshell_core::crc32c::crc32c;
use softshell_core::rng::Pcg32;

use super::SEED;
use crate::error::BenchError;
use crate::harness::{Env, Run, Workload, nanos_since};

/// The bytes of each checksum call.
const BUFFER_BYTES: usize = 64 * 1024;

/// The checksum calls in each run: 256 MiB.
const CALLS: usize = 4_096;

/// The `crc32c` workload.
pub(crate) struct Crc32c {
    buffer: Vec<u8>,
}

impl Crc32c {
    pub(crate) fn new() -> Self {
        Self {
            buffer: vec![0; BUFFER_BYTES],
        }
    }
}

impl Workload for Crc32c {
    fn name(&self) -> &'static str {
        "crc32c"
    }

    fn run(&mut self, _env: &Env, run: u32) -> Result<Run, BenchError> {
        let mut rng = Pcg32::new(SEED, u64::from(run));
        for chunk in self.buffer.chunks_mut(4) {
            chunk.copy_from_slice(&rng.next_u32().to_le_bytes()[..chunk.len()]);
        }
        let mut latencies = Vec::with_capacity(CALLS);
        let mut crc = 0;
        let start = Instant::now();
        for _ in 0..CALLS {
            let call = Instant::now();
            crc ^= crc32c(black_box(&self.buffer));
            latencies.push(nanos_since(call));
        }
        let elapsed = start.elapsed();
        black_box(crc);
        Ok(Run {
            bytes: (CALLS * BUFFER_BYTES) as u64,
            ..Run::timed(latencies, elapsed)
        })
    }
}
