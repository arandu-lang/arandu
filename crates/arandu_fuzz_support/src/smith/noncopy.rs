//! Type-directed non-Copy ownership & drop-conservation synthesizer (RFC 0045 Phase 3).
//!
//! Generates deterministic Arandu programs combining non-Copy heap values
//! (`String`, `Vec<int>`), a plain non-Copy struct (`Holder`, permitting partial
//! moves via `?.`), and a `@Destructor` struct (`Tracked`) that counts every
//! construction and destruction (`CREATED == DROPPED`).
//!
//! Exercises:
//! 1. `?.` partial move of non-Copy field on local and temporary `Option<Holder>`.
//! 2. `?[]` safe indexing on `Option<Vec<int>>` combined with `??`.
//! 3. `Result<Tracked, Tracked>` propagation via `?`, `if let`, and `match`.
//! 4. Conditional move across `if`/`else` branches (drop-flag elaboration).
//! 5. `while` loop reassignment of mutable non-Copy `Tracked`/`String` with `continue`/`break`.
//! 6. `??` null-coalescing on `Option<Tracked>` and `Option<String>`.

use super::synth::SynthesizedProgram;
use super::types::Rng;
use std::fmt::Write as _;

const TAGS: [&str; 4] = ["a", "bb", "ccc", "dddd"];

#[must_use]
pub fn synthesize_noncopy_ownership(seed: u64) -> SynthesizedProgram {
    let mut rng = Rng::new(seed);

    let s1_some = rng.below(2) == 1;
    let s1_temp_some = rng.below(2) == 1;
    let s1_tag_idx = rng.below(TAGS.len() as u64) as usize;
    let s1_tag = TAGS[s1_tag_idx];
    let s1_temp_tag = TAGS[rng.below(TAGS.len() as u64) as usize];
    let s1_id = (rng.below(17) + 1) as i32;

    let s2_some = rng.below(2) == 1;
    let s2_idx = rng.below(2) as usize; // 0 or 1 (in-bounds for the 2-element Vec)
    let s2_v0 = (rng.below(19) + 1) as i32;
    let s2_v1 = (rng.below(19) + 1) as i32;
    let s2_fallback = (rng.below(13) + 1) as i32;

    let s3_ok_propagate = rng.below(2) == 1;
    let s3_ok_match = rng.below(2) == 1;
    let s3_v1 = (rng.below(23) + 1) as i32;
    let s3_v2 = (rng.below(23) + 1) as i32;

    let s4_move_branch = rng.below(2) == 1;
    let s4_v = (rng.below(29) + 1) as i32;

    let s5_trips = (rng.below(5) + 1) as i32;
    let s5_break_at = (rng.below(6) + 1) as i32; // may exceed trips
    let s5_skip_at = (rng.below(5) + 1) as i32;
    let s5_init = (rng.below(11) + 1) as i32;

    let s6_opt_some = rng.below(2) == 1;
    let s6_str_some = rng.below(2) == 1;
    let s6_primary_id = (rng.below(31) + 1) as i32;
    let s6_fallback_id = (rng.below(31) + 1) as i32;
    let s6_str_tag = TAGS[rng.below(TAGS.len() as u64) as usize];
    let s6_str_fallback = TAGS[rng.below(TAGS.len() as u64) as usize];

    // Mirror exact runtime checksum in Rust.
    let mut expected: i32 = 0;
    // Scenario 1
    expected += if s1_some { s1_tag.len() as i32 } else { s1_id };
    expected += if s1_temp_some {
        s1_temp_tag.len() as i32
    } else {
        0
    };
    // Scenario 2
    expected += if s2_some {
        match s2_idx {
            0 => s2_v0,
            1 => s2_v1,
            _ => s2_fallback,
        }
    } else {
        s2_fallback
    };
    // Scenario 3
    let prop_res = if s3_ok_propagate {
        s3_v1 + 10
    } else {
        s3_v1 + 20
    };
    expected += prop_res;
    expected += if s3_ok_match { s3_v2 + 3 } else { s3_v2 + 7 };
    // Scenario 4
    expected += if s4_move_branch { s4_v + 5 } else { s4_v + 1 };
    // Scenario 5
    let mut loop_acc_id = s5_init;
    let mut loop_str_len = 0i32;
    let mut i = 1i32;
    while i <= s5_trips {
        if i == s5_break_at {
            break;
        }
        loop_acc_id = i * 3 + s5_init;
        if i == s5_skip_at {
            i += 1;
            continue;
        }
        loop_str_len += 2;
        i += 1;
    }
    expected += loop_acc_id + loop_str_len;
    // Scenario 6
    expected += if s6_opt_some {
        s6_primary_id
    } else {
        s6_fallback_id
    };
    expected += if s6_str_some {
        s6_str_tag.len() as i32
    } else {
        s6_str_fallback.len() as i32
    };

    let mut source = String::with_capacity(4096);
    let _ = writeln!(
        source,
        r#"import std.alloc.string as strings
import std.alloc.vec as vec
from std.core.option import {{ Option }}
from std.core.result import {{ Result }}

static mut CREATED: int = 0
static mut DROPPED: int = 0

struct Holder {{
    id: int,
    label: strings.String,
    items: vec.Vec<int>,
}}

struct Tracked {{
    id: int,
    label: strings.String,
    items: vec.Vec<int>,
}}

@Destructor
func Tracked.destroy(self: own Tracked): void {{
    unsafe {{
        DROPPED = DROPPED + 1
    }}
}}

func makeHolder(id: int, tag: str, extra: int): Holder {{
    let mut items = vec.Vec<int>.new()
    items.push(id)
    items.push(extra)
    return Holder {{
        id: id,
        label: strings.String.from(tag),
        items: items,
    }}
}}

func makeTracked(id: int, tag: str, extra: int): Tracked {{
    unsafe {{
        CREATED = CREATED + 1
    }}
    let mut items = vec.Vec<int>.new()
    items.push(id)
    items.push(extra)
    return Tracked {{
        id: id,
        label: strings.String.from(tag),
        items: items,
    }}
}}

func optHolder(some: bool, id: int, tag: str): Option<Holder> {{
    if some {{
        return Option.Some(makeHolder(id, tag, id + 1))
    }}
    return Option.None
}}

func optVec(some: bool, a: int, b: int): Option<vec.Vec<int>> {{
    if some {{
        let mut v = vec.Vec<int>.new()
        v.push(a)
        v.push(b)
        return Option.Some(v)
    }}
    return Option.None
}}

func tryStep(ok: bool, v: int): Result<Tracked, Tracked> {{
    if ok {{
        return Result.Ok(makeTracked(v, "ok", v + 1))
    }}
    return Result.Err(makeTracked(v, "err", v + 2))
}}

func propagateStep(ok: bool, v: int): Result<int, Tracked> {{
    let t = tryStep(ok, v)?
    return Result.Ok(t.id + 10)
}}

func optTracked(some: bool, id: int): Option<Tracked> {{
    if some {{
        return Option.Some(makeTracked(id, "opt", id + 3))
    }}
    return Option.None
}}

func optString(some: bool, tag: str): Option<strings.String> {{
    if some {{
        return Option.Some(strings.String.from(tag))
    }}
    return Option.None
}}

func exercise(): int {{
    let mut acc = 0

    // Scenario 1: partial move via `?.` on local and temporary Option<Holder>.
    let h1 = optHolder({s1_some}, {s1_id}, "{s1_tag}")
    let lbl1: Option<strings.String> = h1?.label
    if let Some(s) = lbl1 {{
        acc = acc + (s.len() as int)
    }} else {{
        acc = acc + {s1_id}
    }}
    let lbl2: Option<strings.String> = optHolder({s1_temp_some}, {s1_id}, "{s1_temp_tag}")?.label
    if let Some(s2) = lbl2 {{
        acc = acc + (s2.len() as int)
    }}

    // Scenario 2: safe indexing `?[]` on Option<Vec<int>> combined with `??`.
    let ov = optVec({s2_some}, {s2_v0}, {s2_v1})
    let elem = ov?[{s2_idx} as usize] ?? {s2_fallback}
    acc = acc + elem

    // Scenario 3: Result<Tracked, Tracked> via `?`, `match`, and `if let`.
    let pr = propagateStep({s3_ok_propagate}, {s3_v1})
    match pr {{
        Ok(v) => {{
            acc = acc + v
        }}
        Err(e) => {{
            acc = acc + e.id + 20
        }}
    }}
    let mr = tryStep({s3_ok_match}, {s3_v2})
    if let Ok(t) = mr {{
        acc = acc + t.id + 3
    }} else {{
        acc = acc + {s3_v2} + 7
    }}

    // Scenario 4: conditional move across if/else branches (drop flags).
    let cond_t = makeTracked({s4_v}, "cond", {s4_v})
    if {s4_move_branch} {{
        let moved_t = cond_t
        acc = acc + moved_t.id + 5
    }} else {{
        acc = acc + cond_t.id + 1
    }}

    // Scenario 5: while loop reassigning mutable Tracked and String with break/continue.
    let mut loop_acc = makeTracked({s5_init}, "init", 0)
    let mut loop_buf = strings.String.new()
    let mut i = 1
    while i <= {s5_trips} {{
        if i == {s5_break_at} {{
            break
        }}
        loop_acc = makeTracked(i * 3 + {s5_init}, "iter", i)
        if i == {s5_skip_at} {{
            i = i + 1
            continue
        }}
        loop_buf.pushStr("xy")
        i = i + 1
    }}
    acc = acc + loop_acc.id + (loop_buf.len() as int)

    // Scenario 6: `??` coalescing on Option<Tracked> and Option<String>.
    let ot = optTracked({s6_opt_some}, {s6_primary_id})
    let chosen_t = ot ?? makeTracked({s6_fallback_id}, "fb", 0)
    acc = acc + chosen_t.id

    let os = optString({s6_str_some}, "{s6_str_tag}")
    let chosen_s = os ?? strings.String.from("{s6_str_fallback}")
    acc = acc + (chosen_s.len() as int)

    return acc
}}

func main(): int {{
    let checksum = exercise()
    let created = unsafe {{ CREATED }}
    let dropped = unsafe {{ DROPPED }}
    if created == 0 || created != dropped {{
        return -9999
    }}
    return checksum
}}"#
    );

    SynthesizedProgram {
        source,
        expected_result: expected,
    }
}
