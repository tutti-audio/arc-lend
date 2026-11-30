How arc-lend keeps every free off its readers, and why we believe the
protocol is sound.

## Abstract

arc-lend is a publish cell built for threads that run against a deadline
and must not free memory while they do. Its readers never own what they
read. Each borrows through a slot of its own. The publisher, which alone
holds the values, frees each one on its own thread once no slot can
refer to it. In this note we describe the protocol, argue that it is
sound under the C++20 memory model that Rust adopts, bound the memory it
can retain, and say how we checked it.

## 1. Motivation

Audio callbacks, simulation ticks and control loops often read state that
is too large for an atomic, and that another thread replaces now and then.
The usual tool in Rust is an `Arc`, swapped atomically. With it, whichever
thread drops the last count frees the old value. When that thread is the
one with the deadline, a free of arbitrary size runs inside the deadline,
at a moment no test chose.

Existing designs avoid this in a few ways, which [BENCHMARKS.md] compares:
the writer waits for its readers, drops are routed to a collector thread, or
users follow a discipline that keeps the last count off the reader. We
wanted a cell whose reads *cannot* free, as a property of the types, and
whose writer never waits on a reader. A read is a lend and the loan it
returns: neither holds an owning handle. The writer's operations belong to
a different type, [`Publisher`], which a [`Reader`] does not hold and cannot
reach. The one `Arc` operation left on the reader's side is dropping the
`Reader` itself, which releases its share of the cell.

[BENCHMARKS.md]: https://github.com/tutti-audio/arc-lend/blob/main/BENCHMARKS.md
[`Publisher`]: crate::Publisher
[`Reader`]: crate::Reader

## 2. Overview

Our approach borrows from hazard pointers. Each reader registers once,
ahead of time, and receives a slot: one word on a cache line of its own.
To read, the reader writes the address of the value it is looking at into
its slot, and clears the slot when it is done. It never touches a
reference count. The cell keeps the only owning handle to every value.
When the publisher swaps a new value in, it keeps the old one in a
retirement list until a scan of the slots shows that no reader can still
hold it.

The delicate part is the gap between a reader loading the pointer and
writing it into its slot. Classic hazard pointers close it on the reader,
with a loop that re-reads the pointer until it is stable. We wanted the
reader to be wait-free, so we close the gap on the publisher's side. Before
it loads, the reader writes a *claim*. A publisher that sees a claim does
not wait for it. It keeps every value the reader might be about to load,
and looks again at the next scan. §4 makes this precise, and §5 argues that
it is enough.

## 3. Definitions

- **`current`**: an atomic pointer to the published value. It was made
  from an `Arc`, so the cell owns one strong count of it.
- **Slot list**: one *slot* per registered reader, each on a cache line of
  its own. The list grows by doubling: a first block of one slot, then
  blocks as large as the list so far. Blocks never move, so a reader can
  keep a pointer to its slot. The list never shrinks.
- **Slot word**: what a slot holds: `FREE`, a *claim* or an
  *announcement* (the table below).
- **`owned`**: a flag beside each slot's word, true while a live reader
  owns the slot.
- **`seq`**: a counter of publishes. A value's *sequence number* is what
  `seq` was while the value was current: 0 for the first value, then 1, 2,
  and so on. (Not the *generation* each reader keeps of its own lends, §5.1.)
- **`published_seq`**: an atomic copy of `seq`, on the line of `current`,
  that a lend reads (§5.2). The publisher writes it after its swap, under
  the mutex.
- **Retired list**: the values swapped out and not yet freed, each with its
  sequence number. To *retire* a value is to move it here.
- **`scanned_at`**: what `seq` was at the last scan.
- **Claim record**: for each slot, the claim the last scan saw there (if
  any) and that claim's **floor**: the lowest sequence number of a value
  the claiming reader could still load.
- A retired value is **pinned** while some slot announces it, or some claim
  has a floor at or below its sequence number. A scan frees exactly the
  retired values that are not pinned.

We call the thread that writes the *publisher*; the README and the API docs
call it the writer. Everything but `current` and the slots lives in a
*control block* behind a mutex. The publisher and registration take that
mutex; no reader does.

### 3.1. A slot's life

Each lend takes its reader's slot once around `FREE` → claim →
announcement → `FREE`. A cached lend (§4.2.1) leaves the announcement in
place instead of returning to `FREE`, and the next one may reuse it.

| Word | Written by | Means | A scan that reads it |
|---|---|---|---|
| `FREE` (0) | the loan's drop, `Reader::release` or the reader's drop (`Release`), or registration | no loan | pins nothing |
| claim: `(generation << 1) \| 1`, odd | the reader, starting a lend (`Release`) | mid-lend: what it will load is not known yet | pins every retired value from the claim's floor on |
| announcement: the value's address, even and nonzero | the reader, once it has loaded (`Relaxed`) | holds that value | pins that one value |

Each reader counts its lends in its *generation*, kept on its slot, so two claims by one
reader differ unless the counter has wrapped (§5.1). An `Arc`'s data
pointer is even and nonzero, so an announcement is never mistaken for the
other two.

## 4. The algorithm

Each operation below is written as simplified Rust: the orderings are
the real ones, but the types and helpers are made up for clarity. The
shipped code is in `src/cell.rs`, `src/reader.rs` and `src/slots.rs`.

### 4.1. Registering a reader

```text
// Under the control lock.
fn register(&mut self) -> Reader {
    // Search from where the last registration stopped.
    let i = match self.slots.find(|s| !s.owned.load(Acquire)) {
        Some(i) => i,
        // Every slot is owned: double the list (one slot the first time).
        None => self.slots.grow(),
    };
    self.slots[i].owned.store(true, Relaxed);
    // A forgotten loan may have left an announcement behind.
    self.slots[i].word.store(FREE, Relaxed);
    Reader::on(i)
}

fn drop(reader: &mut Reader) {
    reader.slot.owned.store(false, Release);
}
```

Registration runs on the control side, under the lock, and may allocate a
block. Its `Acquire` read of `owned` pairs with the previous owner's
`Release` when it dropped, so that owner's last store to the slot happens
before the new owner's first. Dropping a reader is a single store, so it
is as cheap as a lend.

### 4.2. A lend

```text
fn lend(&mut self) -> Loan {
    self.slot.generation += 1; // on the slot, so a lend writes only the slot
    self.slot.word.store(claim(self.slot.generation), Release);
    fence(SeqCst);
    let seq = published_seq.load(Acquire);
    let value = current.load(Acquire);
    self.slot.word.store(announcement(value), Relaxed);
    Loan { slot: &self.slot, value, seq }
}

fn drop(loan: &mut Loan) {
    loan.slot.word.store(FREE, Release);
}
```

The reader side is three stores to a line no other reader touches, one
fence and two loads, both from the line `current` is on. It takes no lock, touches no reference count, never
loops or retries, and never frees. So a lend is wait-free and does not
allocate. The `Acquire` load pairs with the publisher's `Release` swap, so
the reader sees the value fully built. The load of `published_seq` before it
is what `Loan::seq` reports (§5.2). We made the announcement `Relaxed`
because the publisher only compares the address, and the fence before it
already orders the reader's earlier accesses (§5, case (b)).

### 4.2.1. A cached lend

```text
fn lend_cached(&mut self) -> Loan {
    let seq = published_seq.load(Acquire);
    let value = current.load(Acquire);
    if self.slot.word.load(Relaxed) == announcement(value) {
        return Loan { slot: &self.slot, value, seq, release: false };
    }
    lend() but with release: false // the full protocol
}

fn drop(loan: &mut Loan) {
    if loan.release { loan.slot.word.store(FREE, Release); }
}
```

A cached loan's drop leaves the slot announcing its value. The next cached
lend loads the pointer, and if its own slot already announces that very
value it takes the loan with no claim and no fence: two loads and a
compare, against three stores and a fence.

It needs no claim because it loads nothing new through the slot. The slot
has announced `value` without a break since the full lend that loaded it,
and a scan frees nothing it finds announced (§5, case (a) applies to that
earlier lend, and nothing has cleared the word since). Only the owner
writes its slot, so its `Relaxed` load reads its own last store. An address
cannot be reused while it is announced, so a match is the same value, not a
new one at an old address. A mismatch, or a slot that holds `FREE` or a
claim (odd, so never equal), falls back to the full protocol, which
overwrites the old announcement. The publish number is loaded before the
pointer, as in a lend, so §5.2 holds unchanged.

Reads made through a cached loan are ordered before any free of its value
by whichever `Release` store next changes the slot: a claim, a plain
loan's drop, `Reader::release`, or the reader's drop.

### 4.3. A publish

```text
// Under the control lock.
fn publish(&mut self, value: Arc<T>) {
    // The only allocations, before anything changes.
    self.retired.reserve(1);
    let mut freeable = take(&mut self.spare);
    let old = self.current.swap(value, Release);
    self.retired.push((old, self.seq));
    self.seq += 1;
    published_seq.store(self.seq, Release);
    self.scan(&mut freeable);
    // After unlocking: drop `freeable`, and keep its buffer for next time.
}
```

The publish does its only allocations first, so a panic there leaves the
cell untouched. It then swaps, retires the outgoing value and scans
(§4.5). The values the scan collects are dropped after the lock is
released, since a destructor is arbitrary code and may itself publish to
the cell.

The publisher never waits on a reader. It does not spin on a claim: the
claim pins what the reader might load, and the next scan looks again. A
held loan pins only its own value. We tried the alternatives before
settling on this. A publish that waited on a held loan would deadlock a
thread that lends and then publishes. One that waited on a claim could be
stalled by a reader descheduled between two of its instructions.

### 4.4. A reclaim

```text
// Under the control lock.
fn reclaim(&mut self) {
    if self.retired.is_empty() {
        return; // no fence, no scan
    }
    let mut freeable = take(&mut self.spare);
    self.scan(&mut freeable);
    // After unlocking: as in a publish.
}
```

A reclaim is a publish without the swap. With nothing retired it returns
at once, which lets a host call it every tick for every cell it owns. We
argue that skipping the scan then keeps exactly what scanning would. Every
publish ends with a scan that sets `scanned_at = seq`, so here `scanned_at`
already equals `seq`. A claim that this scan would record for the first
time would get `scanned_at` as its floor, and the next scan, which reads
`scanned_at` before advancing it, gives it the same floor. A claim the
last scan recorded keeps its floor either way. The only other thing a scan
could change is the records of slots that are free or announcing, which it
clears, and the next scan clears them in the same way.

### 4.5. A scan

```text
fn scan(&mut self, freeable: &mut Vec<Arc<T>>) {
    fence(SeqCst);
    let mut floor = u64::MAX;
    let mut announced = Set::new();
    for (slot, record) in self.slots.iter().zip(&mut self.records) {
        match slot.word.load(Acquire) {
            Free => *record = None,
            Announced(addr) => {
                *record = None;
                announced.insert(addr);
            }
            Claim(word) => {
                // The same claim the last scan saw keeps the floor it got then.
                let since = match record {
                    Some(seen) if seen.word == word => seen.floor,
                    _ => self.scanned_at,
                };
                *record = Some(Record { word, floor: since });
                floor = floor.min(since);
            }
        }
    }
    self.scanned_at = self.seq;
    freeable.extend(
        self.retired.extract_if(|(value, seq)| *seq < floor && !announced.contains(value)),
    );
}
```

A scan reads every slot once, after the fence, and then filters the
retired list in one order-preserving pass, so values are freed oldest
first. The announced addresses are sorted and each retired value is looked
up by binary search. A scan neither allocates nor drops, so nothing in it
can unwind with a value half-moved.

## 5. Correctness

We argue in C++20's terms, which are Rust's, and name the rule each step
rests on.

**The guarantee.** If a reader's lend loads a value `V`, then everything the
reader does through that loan happens before any free of `V`.

Fix such a lend. Call its claim store `C`, its fence `Fr` and its load of
`current` `R`. Let `S` be a scan, by a publish or a reclaim, that frees
`V`, and call its fence `Fp`. `V` was retired by a swap `X` that happens
before `Fp`: `X` is sequenced before `Fp` in the same publish, or reaches
it through the mutex from an earlier publish. `SeqCst` fences are totally
ordered, so either `Fp` precedes `Fr` or `Fr` precedes `Fp`.

| Reader (one lend) | Publisher (one publish) |
|---|---|
| `C`: store the claim (`Release`) | `X`: swap `current` (`Release`) |
| `Fr`: `fence(SeqCst)` | `Fp`: `fence(SeqCst)` |
| `R`: load `current` (`Acquire`), getting `V` | `S`: read every slot (`Acquire`) |
| announce `V` (`Relaxed`) | free what is not pinned |

Each column is in program order. For a reclaim, `X` is the last publish's
swap, and reaches `Fp` through the mutex. Step 1 rules out `Fp` coming
first, and the cases after it cover `Fr` coming first.

**Step 1.** `Fp` does not precede `Fr`.

*Why:* suppose it does. `X` happens before `Fp`, and `R` is sequenced
after `Fr`, so `R` reads `X` or a later write of `current`
([atomics.order]/4.4: had `R` been coherence-ordered before `X`, then with
`Fr` happening before `R` and `X` happening before `Fp`, `Fr` would
precede `Fp` in the total order). Every write of `current` from `X` on
stores a value other than `V`, so `R` does not load `V`, which contradicts
our choice of lend.

So `Fr` precedes `Fp`. By the same clause, with `C` sequenced before `Fr`,
`S`'s read of the slot sees `C` or a later write to the slot. We take each
possibility in turn.

- **(a) The announcement of `V`.** Then `V` is announced, so `S` does not
  free it.
- **(b) A later write by the same reader.** This is `FREE` from the loan's
  drop or the next lend's claim, both `Release`, or a later announcement,
  which the next lend's fence precedes (a `SeqCst` fence is also a release
  fence). `S`'s `Acquire` read synchronizes with that write, so the
  reader's accesses through its loan of `V` happen before the scan, and so
  before the free. This is why the claim is `Release`: a `Relaxed` claim
  would order nothing before the scan, and `V` could be freed under the
  previous loan.
- **(c) A write by a later owner of the slot.** The registration that
  handed the slot on read the reader's `Release` drop of `owned` with
  `Acquire`, and ran under the mutex before `S`. The new owner's stores
  come after that registration. Either way, the reader's loan happens
  before the free.
- **(d) `C` itself.** The reader is mid-lend, and `S` keeps every retired
  value whose sequence number is at or above the claim's floor. Step 2
  shows that `V`'s is, so `S` does not free `V`.

A read of `FREE` from before `C` is not among the cases: since `Fr`
precedes `Fp`, `S`'s read is at `C` or later in the slot's modification
order. With Step 2, that covers every case, so the guarantee holds.

**Step 2.** In case (d), the floor `S` gives the claim is at most `V`'s
sequence number.

*Why:* let `S'` be the scan before `S`, with fence `Fp'`.

- *`S'` saw a different word in this slot, or the slot did not exist yet.*
  The floor is `scanned_at`, the sequence number of the value current at
  `S'`. `S'` happens before `S` through the mutex, and `S` read `C`, so by
  read-read coherence `S'` read `C` or an earlier write. It did not read
  `C`, so it read an earlier one. Had `Fr` preceded `Fp'`, `S'` would have
  read `C` or later, so `Fp'` precedes `Fr`. (If the slot was registered
  after `S'`, then `S'` happens before the registration, which happens
  before `C`, with the same result.) Every swap up to `S'` happens before
  `Fp'`, so by the argument of Step 1, `R` loads the value current at
  `S'` or a later one. Its sequence number is at least `scanned_at`.
- *`S'` saw this same claim word.* The reader has not moved since then,
  and the floor is the one `S'` recorded. The same argument, applied one
  scan further back, shows it bounds what `R` can load.

### 5.1. Reused claim words

A claim word can repeat: the generation counter wraps, or a word recorded
for one owner of a slot is matched by the next. The scan then keeps the
older floor. `scanned_at` only grows, so an older floor pins a superset of
what the right one would. Mistaking one claim for another can only make
the scan keep more, never free early.

### 5.2. The publish number a loan reports

**The guarantee.** If a loan reports `seq() == k`, its value is the one
published as number `k` or a later one. So the number is never newer than the
value (where it does not wrap, see *Width*): a reader can be told "changed" for a change it already holds, and is
never told "unchanged" over one it has missed.

A publish makes number `n` as two writes in program order, under the mutex:
`X_n`, the swap of `current` (`Release`), then `N_n`, the store of `n` to
`published_seq` (`Release`). A lend sequences `Q`, a load of `published_seq`
(`Acquire`), before `R`, its load of `current`.

*Why `R` does not read older than `X_k`.* Say `Q` reads the store `N_k`,
so the loan reports `k`. `N_k` synchronizes with `Q`, and `X_k` is
sequenced before `N_k`, so `X_k` happens before `R`, which `Q` precedes. By
write-read coherence ([intro.races]) `R` reads `X_k` or a later write of
`current`, so the value is number `k` or a later one. The swaps and the
stores to `published_seq` are in the same order, since the mutex serializes
publishers and each releases it after its pair of writes. (A cell made with
number 0 has no `N_0`: `Q` reads the initial value, and every value is number
0 or later.)

*Why the number can trail the value.* `R` can read a swap `X_m` whose `N_m`
`Q` did not see, because `Q` came first or the publisher was between the two
writes. The loan then reports a number below `m`, and the lend after it
reports `m` or later. This is the one-sided error the contract allows.

*Why a reader misses nothing for good.* A reader's loads of `published_seq`
read it in modification order (read-read coherence), so its numbers never go
down. Once the last publish `n` happens before a lend (a thread join, or
a flag read with `Acquire`), `N_n` is visible to it, and it reads `n` at
`Q` and the final value at `R`. A reader that compares each number with
the last it saw therefore sees a difference after each publish, at the
latest on its first lend after the last publish happens before it.

*Why the load does not weaken §5's protocol.* `Q` is a load of an integer
that is never dereferenced and never announced. Step 1 of §5 rests on `C`,
`Fr` and `R` and their program order; `Q` sits between `Fr` and `R` and adds
no edge those steps use, and the publisher's `N_n` is after `X_n` and before
`Fp` in the publish, so it does not move `X_n` relative to `Fp`. A scan never
reads `published_seq`: it reads `seq`, under the mutex.

*Width.* On a target with 64-bit atomics `published_seq` is an `AtomicU64`.
Without them it is an `AtomicUsize` holding the low `usize::BITS` bits of
`seq`; the reported number then wraps at 2^`usize::BITS` publishes (2^32 on
a 32-bit target, 2^16 on a 16-bit one). A wrap makes the number go down, so
the guarantee and the monotonicity above hold between wraps only, and a
reader that lends less often than once per wrap could see a number repeat. `seq` itself, which the scan
uses, stays a `u64` under the mutex.

## 6. What a reader can pin

An announcement pins one value, so loans held across iterations pin at
most one value per registered reader. A reader that lends with
`lend_cached` pins its last value between lends too, the way any cache
does, until it next lends, releases or drops; still one value per reader. A claim pins every value retired
from its floor on. For a reader that announces promptly, that is the one
or two values current around its lend.

The case we find least comfortable is a reader preempted between its claim
and its announcement, two instructions apart. It pins everything retired
while it is preempted, and the first scan after it announces frees all of
that except the value it holds. The bound is the number of publishes
during the preemption, not a fixed count. We accepted it as the price of a
publisher that never waits on a reader. The cell reports the backlog
through `retired_len` and the count `reclaim` returns, and leaves the
policy to the host.

## 7. Cost

| Operation | Thread | What it does |
|---|---|---|
| `Publisher::reader` | control | the mutex; a walk for an unowned slot from where the last registration stopped; when every slot is owned, a new block that doubles the list (an allocation) |
| `Reader::lend` | reader | a `Release` store, a `SeqCst` fence, two `Acquire` loads (the publish number and the pointer, on one line) and a `Relaxed` store, all on the reader's own cache line except the loads |
| drop a `Loan` | reader | one `Release` store |
| drop a `Reader` | any | one `Release` store, and its share of the cell |
| `Publisher::publish` | publisher | the mutex; a swap, a store of the publish number and a `SeqCst` fence; one `Acquire` load per slot; a sort of the announced addresses; one pass over the retired list; the frees, after the lock. It allocates only when the retired list grows or the reused free buffer is too small |
| `Publisher::reclaim` | publisher | a publish without the swap, or the mutex alone when nothing is retired |
| `Publisher::current` | publisher | the mutex and a strong-count increment |
| `Publisher::seq` | publisher | the mutex |
| `Publisher::retired_len` | publisher | the mutex |

Memory is the pointer and one cache line per slot (128 bytes on x86-64 and
aarch64, 64 elsewhere), kept at the high-water mark of readers rounded up
to a power of two. On the publisher's side there are also the retired list
and one claim record per slot.

What these costs came to in practice, against other cells, is in
[BENCHMARKS.md](https://github.com/tutti-audio/arc-lend/blob/main/BENCHMARKS.md).

## 8. Verification

A test that a reader never allocates cannot establish the guarantee. The
hazard is a race between a reader and a publisher, and a single-threaded
test explores none of its schedules. We rely instead on three checks.

- **The types.** A `Loan` holds no owning handle, so dropping one cannot
  run a destructor. The compiler checks this.
- **loom.** Under `--cfg loom`, the cell's atomics, fences and mutex are
  loom's, so `tests/loom.rs` explores the shipped code rather than a model
  of it.
- **miri.** Its weak-memory emulation runs the unit tests, including a
  multi-reader stress test, over many scheduling seeds.

We want to be clear about what these leave open. loom's `SeqCst` fences are
stronger than C++'s, and it does not explore load buffering. Its models
run two or three threads and a few publishes each. So we read a passing
model as support for the argument in §5, not a replacement for it, and
miri as a second, independent check.

## 9. Related work

The slots are hazard pointers (Michael, 2004) with the reader's validation
loop removed. The claim's floor is close in spirit to Hazard Eras
(Ramalhete and Correia, 2017), where a reader protects a range of eras
rather than one pointer. Here the reader writes no era: the publisher
infers the range from two consecutive scans. RCU and `left-right` keep the
reader cheap by making the writer wait for readers to leave. We chose to
make the writer keep memory instead.

### When another cell fits better

arc-lend trades generality for one guarantee: a reader never frees. When
that guarantee is not needed, a more general cell is the better choice.

- **No thread has a deadline**, or readers may free: a general-purpose
  swappable `Arc` (such as `arc-swap`) needs no registration and has a
  larger API.
- **A reader must own the value** past one iteration: an owning cell with
  a collector thread.
- **One reader, and a value cheap to overwrite in place**: a triple
  buffer.
- **A small value that fits in an atomic**, or one never read on a
  deadline: a plain atomic, or a `Mutex`.

What arc-lend costs against other cells, measured, is in
[BENCHMARKS.md](https://github.com/tutti-audio/arc-lend/blob/main/BENCHMARKS.md).
