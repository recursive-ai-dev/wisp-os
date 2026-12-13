# Save Disk Format (v3)

This is the on-disk layout `src/save_format.rs` uses for persistent WISP
program state. It supports both legacy raw save disks and the dedicated
GPT save partition created by the live installer. An installed disk can
therefore hold the boot files and saved state without either region
overwriting the other.

The same format runs over every storage transport the kernel mounts:
AHCI (SATA), NVMe and USB mass storage (`src/storage.rs` dispatches; the
shell's `disks`/`disk <n>` commands select among them). A 4Kn drive is
supported read-only through a read-modify-write path; formatting needs
512-byte native blocks.

Apps are still read into memory through firmware before Boot Services
exit. Native persistence accesses only the selected save region;
`save()`/`load()`, the shell's `keys` and `delete`, and explicit `format`
operate on that region. This document specifies the save bytes and the
ownership checks implemented by `src/save_format.rs`.

If you only need to *use* persistence from a WISP script, you don't
need this document -- see `save(key, value)`/`load(key)` in
`docs/WISP_LANGUAGE.md`. This document is for anyone reading or
modifying the raw bytes: `src/save_format.rs` itself, `tests/
ahci_test.py`'s direct on-disk assertions, or a hex-editor session
against a `save.img` file.

Format version 2 replaced version 1 in the release after v1.0.0. The
difference, in one sentence: version 1 overwrote a value in place, so a
power cut in the middle of a save could destroy the old value without
writing the new one; version 2 never overwrites a live value, so a save
interrupted at any point leaves either the old value or the new one.
Version-1 disks keep working -- see "Version 1" below.

Format version 3 (Horizon 3, item H3-1) extends version 2 in one
direction: a value too large for one slot is stored as a **chain** of
slots -- one *head* slot plus linked *data* slots -- with the same
copy-on-write commit point and the same crash guarantees as every other
save. The superblock is unchanged: the version byte stays `2` and the
geometry it describes is the same, because the new record types
announce themselves in their own state bytes and version-2 single-slot
records are still exactly what they were. The headline limit moves from
4047 to 65,541 encoded bytes (`MAX_CHAINED_VALUE_LEN`: a 64 KiB payload
plus the 5 bytes of a string's tag and length).

## Why not a real filesystem

The installer creates a FAT32 boot volume, but normal shell and WISP
execution serves `APPS/*.wisp` from its read-only RAM snapshot. A WISP
script's persistent state is a handful of named values. A flat,
fixed-slot key/value store keeps save updates simple to reason about:
there is no allocation graph or fragmentation, and an interrupted save
does not require filesystem recovery. Format version 3 does not change
this: a chained value is still a handful of fixed slots in fixed
locations, linked to their head by slot index.

## Selecting the save region

The kernel mounts its first usable disk on the selected transport
(`src/storage.rs`): AHCI, NVMe or USB mass storage. A legacy raw store
begins at physical LBA 0. On a partitioned disk, the save store must be
inside a GPT partition with type GUID
`7c2b7e91-51d0-4a2e-916e-574953505356`. The live installer creates this
partition at physical LBA **133120**, immediately after its 64 MiB EFI
System Partition, and initializes an empty store there.

Before accepting a GPT save partition, discovery validates the primary
header and partition-table CRCs, metadata geometry, every partition's
bounds, and the absence of overlapping partitions. Duplicate or
undersized WISP save partitions are rejected. Discovery supports at
most 128 entries of 128 bytes each; an unsupported table is refused
rather than guessed at. It does not repair corrupt GPTs or fall back to
the backup header.

An MBR disk without a valid WISP GPT partition, or a malformed GPT,
cannot be formatted as a raw save disk. Disk selection and discovery are
read-only. A blank or unpartitioned disk can still be explicitly
provisioned as a legacy raw store.

Discovery identifies a partitioned disk by its partition structures
**before** the raw-store magic: a former raw store that was later
repartitioned can carry the magic in its (preserved) MBR boot code, and
honoring it there would mount physical LBA 0 and overwrite the GPT
metadata on the first save. A store the kernel provisions zeroes sector
0 before writing the magic, so it never carries an MBR boot signature.

## Sector and slot layout

All addressing is in 512-byte logical sectors (LBAs), matching
`src/ahci.rs`'s `SECTOR_SIZE`. All LBAs below are **relative to the save
region**, unless explicitly described as physical. Add the discovered
region's starting LBA to obtain a physical disk address.

```
Relative LBA 0:           superblock (this one sector only)
Relative LBA 1 ..= 512:   64 fixed-size slots, 8 sectors (4096 bytes) each
```

64 slots is deliberately small and fixed rather than derived from disk
size, which keeps every slot's LBA a simple constant calculation: slot
`i`'s first sector is `LBA (1 + i * 8)`. The store holds at most **63
keys**: a new key is refused once 63 slots are occupied, so one slot
always remains free for a single-slot update written copy-on-write (see
"Saving" below). A value too large for one slot simply occupies
several -- one chain head plus linked chain data slots (see "Records"
below) -- and needs that many free slots at once; see "Chained values"
for the exact limits.

### Superblock (relative LBA 0, 512 bytes)

| Offset | Size | Field | Value |
| --- | --- | --- | --- |
| 0 | 9 bytes | magic | ASCII `"WISPSAVE1"` |
| 9 | 1 byte | format version | `2` (`1` is still read, see "Version 1"; version 3 does **not** change this byte -- see "Versioning") |
| 10 | 2 bytes | slot count | `u16`, little-endian; currently `64` |
| 12 | 4 bytes | slot size | `u32`, little-endian; currently `4096` |
| 16 | 496 bytes | reserved | zeroed |

The magic names the store, not its layout -- that is the version
byte's job -- so it stays `"WISPSAVE1"` across versions. Because
version 3's records self-identify through their state bytes, the
version byte alone no longer tells the whole story: a store whose
superblock says `2` may hold version-3 records as well.

At boot `save_format::probe` only reads region-discovery metadata and
the selected region's superblock. It mounts a store only if its
superblock matches completely: magic, a supported version (1 or 2),
slot count and slot size. All other content remains untouched:

- an all-zero superblock is a blank store or an interrupted `format`;
- other bytes in an eligible region are foreign data;
- a partitioned disk without an eligible save region is foreign;
- WISP magic with another version or geometry is unsupported, never
  silently reinterpreted.

### Provisioning (`format`)

The shell's `format` command checks region ownership, then prints the
device's AHCI port, model, serial, capacity and exact physical sector
range. It proceeds only if the user types `ERASE`. The overwritten
range is always 513 sectors (256.5 KiB): physical LBA 0–512 on a raw
store, or 133120–133632 on a disk using the installer's layout. A
foreign partitioned disk is refused before the confirmation prompt.

`save_format::provision` then:

1. zeroes the region's superblock, invalidating any previous store, and
   flushes;
2. zeroes every sector of all 64 slots and flushes;
3. writes a version-2 superblock and flushes.

The superblock is published last, so a power loss or write error at an
earlier point leaves a store that `probe` reports as blank or foreign,
never one it accepts with stale slot contents. The installer initializes
the same version-2 superblock and empty slots while creating a new disk.
This is unchanged in version 3: a freshly provisioned store already
accepts chained records, because chainedness is a property of the
records, not of the superblock.

Every save-data access is checked against relative LBA 0–512 before
translation to a physical address. Reads needed to discover the GPT may
fall outside that range; save writes and `format` cannot touch the
partition table, EFI partition or any adjacent partition.

### Records (4096 bytes = 8 sectors each)

A slot is either free or holds one *record*. There are three record
types, plus the legacy version-1 kind: a single-slot copy of one key's
value (the only kind versions 1 and 2 wrote, still the only kind
`save` writes), and -- since format version 3 -- a chain head and its
chain data slots, which together hold one value too large for a single
slot. Every record's whole header fits in its first sector, so scanning
the store still reads 64 sectors, plus the metadata reads needed to
discover the save region.

**A single-slot copy** (state `2`):

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 byte | state: `0` = free, `2` = a committed single-slot copy (`1` = a version-1 copy, see "Version 1") |
| 1 | 32 bytes | key: zero-padded UTF-8, 1 to 32 bytes, no NUL bytes |
| 33 | 4 bytes | value length, `u32` little-endian: the length of the whole encoded value, 1 to 4047 bytes |
| 37 | 4 bytes | checksum: FNV-1a/32 (see below) |
| 41 | 8 bytes | generation, `u64` little-endian |
| 49 | up to 4047 bytes | the encoded value (see "Value encoding") |

Any other state byte is corruption -- such a slot is left alone and
belongs to no key. A free slot's first sector is all zeros; nothing
past a free header is ever read, so the rest of a freed slot may still
hold old bytes.

**A chain head** (state `3`) holds the beginning of a multi-slot value
and everything readers need to find the rest:

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 byte | state: `3` = chain head |
| 1 | 32 bytes | key: zero-padded UTF-8, 1 to 32 bytes, no NUL bytes |
| 33 | 4 bytes | total value length, `u32` little-endian: the length of the *whole* encoded value, 4048 to 65,541 bytes |
| 37 | 4 bytes | checksum: FNV-1a/32 (see below) |
| 41 | 8 bytes | generation, `u64` little-endian |
| 49 | 2 bytes | first data slot index, `u16` little-endian |
| 51 | up to 4045 bytes | the first 4045 bytes of the encoded value, inline |

A head's length field must be greater than 4047 -- a value that small
belongs in a single-slot copy, and a head claiming otherwise is corrupt
-- and at most 65,541 (`MAX_CHAINED_VALUE_LEN`). A well-formed head
always points at a data slot (`0xFFFF`, "none", is corrupt here),
because a chained value is by definition longer than one slot can hold.

**A chain data slot** (state `4`) carries one chunk of the value's
remainder. It has no key field and no checksum of its own: it is
reached only by walking a head's chain, and the head's checksum covers
its bytes.

| Offset | Size | Field |
| --- | --- | --- |
| 0 | 1 byte | state: `4` = chain data |
| 1 | 8 bytes | head generation, `u64` little-endian: the generation of the head this chunk belongs to |
| 9 | 2 bytes | chunk index, `u16` little-endian: `0` for the first data slot, +1 for each following one |
| 11 | 2 bytes | next data slot index, `u16` little-endian (`0xffff` = last chunk) |
| 13 | 2 bytes | chunk length, `u16` little-endian: 1 to 4081 bytes |
| 15 | up to 4081 bytes | the chunk's payload bytes |

A well-formed chain runs: from the head's `first data slot`, through
each slot's `next data slot`, chunk indexes `0, 1, 2, ...` in order,
every chunk belonging to the head's generation, chunks' lengths summing
to exactly the head's total length, and the last chunk's `next data
slot` = `0xffff`. `load` checks every one of these while reassembling
(see "Reading a chained value"), and a chain can also never visit the
same slot twice -- walks are bounded by the slot count and a visited
set, so a corrupt `next` pointer can at worst produce a corruption
error, never a loop or a wrong value.

### Generations and winners

A key may briefly have more than one copy on disk (see "Saving"). Every
reader -- `load`, `keys`, and the writers' own scans -- uses exactly one
of them, the key's **winner**: the copy with the highest generation,
ties broken by the lowest slot index. A "copy" here is a single-slot
copy or a chain head; chain data slots are not copies -- they carry no
key, never compete for winner status, and are visible only through the
head that links them. Every other copy of the key is *stale*:
invisible, and freed by the next `save` or `delete`.

A copy whose generation field reads `u64::MAX` is never selected as a
winner. That field is inside the checksum span, so a corruption landing
there also breaks the checksum -- but without this rule it would keep
winning forever, and no new copy could ever be written with a higher
generation: the key would be permanently unreadable *and* unrepairable.
With the rule, the damaged copy is simply invisible (the key reads as
absent, or an older copy would win if one survived), and the documented
repair-by-overwrite always works.

If the winner fails its checksum, `load` reports corruption. It never
falls back to an older copy: that would silently hand back a value the
program had already replaced.

Reclamation validates the winning copy's length and checksum before
freeing that key's duplicates. If that validation fails and the operation
is not an explicit replacement of that key, every copy is left untouched.
A `delete` counts as an explicit replacement of its own key: a corrupt
winner never blocks deleting that key's stale siblings, or the key
itself. Saving over the damaged key can repair it when a free slot
exists: its old copies remain until the new value commits, then are
retired. If there is no free slot, recovery fails without sacrificing
the remaining intact copy. Device read errors are propagated even during
explicit recovery.

Reclamation of chained records follows the same rule, extended to
orphans. A chain data slot is freed only when nothing surviving can
need it: either it is linked from a stale copy that is itself being
freed (that key's winner having validated), or no head links to it at
all -- an orphan left behind by an interrupted chained save or an
interrupted retirement. Slots linked from any key's winner chain are
excluded from stale-copy reclamation outright: chain-data headers carry
no checksum, so a corrupted link inside a stale copy's chain must never
authorize freeing a winner's live data. Marking which slots are in use
needs only the already-scanned headers, so winners whose keys have
nothing to free are not re-read. A corrupt winner's chain data is left
in place (as long as its head still links to it), so explicitly saving
over the key can still repair the whole set. And all validation of
about-to-be-freed copies happens before the first free, so a corrupt
winner discovered partway through can never leave a partially reclaimed
store.

Every mounted operation also revalidates the superblock before scanning
slots or reclaiming copies. Media that changed to a foreign or unsupported
format after mounting is refused before any save or delete writes.

### Checksum

`fnv1a32`, the standard 32-bit FNV-1a algorithm (offset basis
`0x811c_9dc5`, prime `0x0100_0193`), computed over the record's bytes
0..37 (state, key, value length) followed by bytes 41..49+length
(generation, then the value) -- everything a single-slot copy says,
except the checksum field itself. Not the zero padding after the value.

Covering the header matters as much as covering the value: a bit flip
that raised a stale copy's *generation* would otherwise make it the
winner, and `load` would return an old value as if it were current.

A chained value's checksum is computed by the head, over three spans:
the head's bytes 0..37 (state, key, total length), its bytes 41..51
(generation and first data slot), and the *entire* encoded value -- the
head's inline payload followed by every data slot's payload, reassembled
in chain order. The data slots carry no checksums of their own: their
headers are validated structurally (the head generation and chunk index
they claim must match the chain being walked), and their bytes are
covered by the head's single checksum. A flipped bit anywhere in a
chain -- in a payload byte, or in a field that would splice the chain
differently -- is caught by one of those two checks and reported as
corruption, never returned as part of the value. Covering the
first-data-slot pointer matters as much as covering the value: a bit
flip there would splice the head onto the wrong chain or none at all.

This is not a cryptographic checksum -- it exists only to catch
accidental corruption (a torn write, a stray bit flip), the same "good
enough for its actual job, explicitly not cryptographically secure"
standard `src/shell.rs`'s xorshift64 `rand()` already uses. A mismatch
is a hard error, never a silent "not found" or a silently wrong value.

## Saving: copy-on-write

Saving never overwrites a key's winner. There are two write paths, and
both are copy-on-write:

- **`save`** -- the WISP `save()` builtin, the shell's `save` command,
  and the kernel's own `sys.*` settings -- writes single-slot copies
  only, and rejects an encoding longer than 4047 bytes.
- **`save_chained`** -- project sources (`prog.<name>`) and the shell's
  file text (`file.<name>`) -- writes a single-slot copy when the
  encoding fits in one slot and a chain when it does not. For small
  values it writes the identical single-slot record `save` would, so
  the two paths agree on every disk byte below the chain threshold.

Reads are shared: `load`, `keys` and `delete` handle single-slot copies
and chains alike, and cannot tell which path wrote a value.

### A single-slot save

A single-slot save never overwrites a key's winner. It:

1. scans every slot's header; validates winners before freeing their
   stale copies and flushes (so a later step can never let an older
   generation resurface);
2. refuses if the key is new and 63 slots are already occupied (the
   one-slot headroom every update needs);
3. if the store is still version 1, upgrades it (see "Version 1");
4. writes the new copy -- generation = the old winner's + 1, or 1 for a
   new key -- into the first free slot: first the value sectors past the
   slot's first sector, then a flush; then the first sector (header,
   generation, checksum), then a flush. **That flush is the commit
   point**: from here the new copy is the winner;
5. frees the key's previous copies and flushes.

A device's write cache may persist any of the writes not yet flushed,
in any order, when power is lost. Walking through the steps under that
model:

- before step 4's last flush, the new copy's first sector either never
  reached the media or is not yet guaranteed to -- if it did not, the
  slot still reads as free, and the old copy is still the winner; if it
  did, the value sectors it covers were flushed *before* it was even
  written, so it is complete;
- after it, the new copy is complete and has the higher generation, so
  it is the winner whether or not step 5 survived;
- nothing else on the disk is written, apart from freeing copies no
  reader uses.

So after a crash at any point, `load(key)` returns the old value or the
new one -- never an error, never nothing -- and every other key is
unchanged. `save` reports success only once step 4's commit flush has
completed; if only step 5 fails, the save has still taken effect, and
it says so (the old copy is merely stale until the next save).

A value small enough to fit in the first sector beside the header (up
to 463 encoded bytes) skips step 4's first flush: there is nothing for
the header to get ahead of.

### A chained save (format version 3)

An encoding longer than 4047 bytes cannot fit in one slot, so
`save_chained` writes it as a head plus a chain of data slots. It first
computes how many slots it needs -- one head, plus one data slot per
4081 bytes past the head's 4045-byte inline payload -- and refuses
unless that many slots are free *at once*: the key's previous copy
(single-slot or an older chain) still occupies its slots until after
the new value commits, so old and new must fit side by side. It then:

1. scans every slot's header; validates winners before freeing their
   stale copies and any orphaned chain data, and flushes;
2. refuses if the key is new and 63 slots are already occupied, or if
   not enough slots are free for the new chain (the error says to
   delete a key first);
3. if the store is still version 1, upgrades it, exactly as a
   single-slot save would;
4. writes the new chain -- generation = the old winner's + 1, or 1 for
   a new key -- into the lowest-indexed free slots (head first, then
   data slots, in chain order): every data slot completely (its header
   sector, then its payload sectors), then the head's sectors 1..=7
   (the inline payload), then a flush; then the head's sector 0 -- state
   `3`, key, total length, whole-chain checksum, generation, first data
   slot -- then a flush. **That second flush is the commit point**:
   from here the new chain is the winner;
5. frees the key's previous copies and flushes, then frees their chain
   data slots and flushes.

There is no small-value shortcut here, unlike a single-slot save: a
chain head's inline payload (4045 bytes at offset 51) always runs past
the first sector, so a chained save always has both flushes.

Walking through a power loss under the same model:

- before the first flush, some subset of the data slots and head
  payload sectors may have reached the media, in any order. The head's
  first sector is still zeros -- it has not been written yet -- so the
  head slot reads as free ("nothing past a free header is ever read"),
  and whatever data slots were written are unreferenced orphans. The
  old value is untouched and still the winner;
- between the two flushes, the head's sector 0 has either not survived
  -- as above -- or is durable; if it is, everything it references was
  flushed *before* it was written, so the new chain is complete and has
  the higher generation: it is the winner;
- after the commit flush, the new value is durable whether or not step
  5 survived. A crash mid-retirement can leave the old head freed with
  its data slots still on disk -- orphans, reclaimed by the next
  operation -- or everything freed; either way readers see the new
  value.

So, as with single-slot saves, after a crash at any point `load(key)`
returns the old value or the new one -- never an error, never nothing
-- and every other key is unchanged. `save_chained` reports success
only once the commit flush has completed; failures while freeing the
old copies are housekeeping, not errors (the old chain is merely stale
and orphan-prone until the next save or delete reclaims it).

`tests/host/tests/save_format_v3.rs` checks this with the same
exhaustive model the single-slot tests use: it stops the device at
every write/flush boundary of a chained update, builds an image for the
no-writes, all-writes and single-write subsets of whatever was left
unflushed, checks both keys on every image, and requires a follow-up
save to reclaim every orphaned data slot.

### Reading a chained value

`load` follows the winner head's `first data slot` and re-reads the
head's first sector, refusing if it changed under the scan. It then
walks the chain, checking at each step that the slot is chain data, its
head generation and chunk index match the chain being walked, its chunk
length is plausible (1..=4081, and the running total never exceeds the
head's declared length), and no slot is visited twice. The reassembled
bytes must total exactly the head's length, and only then is the head's
checksum verified over the whole value. Any failure is a hard
corruption error -- the value is never partially decoded and never
papered over with an older copy.

### Deleting

`delete(key)` -- the shell's `delete` command, or saving `nil` from a
script -- frees stale copies and flushes, then frees the winner and
flushes. For a chained winner it frees the head slot first -- which is
what makes the value disappear, since its data slots are unreachable
the moment the head is gone -- flushes, then frees the head's data
slots and flushes. A crash leaves the current value or nothing, never
an older one, and at worst a set of orphaned data slots that the next
save or delete reclaims. Saving `nil` deletes because `load` already
reports a missing key as `nil`: the two were never distinguishable, and
this way the slots are freed instead of spent on a value that means
"nothing".

## Chained values (format version 3)

**When chains are used.** Only `save_chained` writes chains, and only
when the encoded value is longer than 4047 bytes; anything smaller is
written as an ordinary single-slot copy. A value of 4048 to 65,541
encoded bytes becomes a chain of 2 to 17 slots. Nothing larger can be
stored: `save_chained` fails with an explicit error (never truncates)
once the encoder passes `MAX_CHAINED_VALUE_LEN` -- 65,541 bytes, sized
as a 64 KiB payload plus the 5 bytes of a string's tag and length, so a
string of exactly 64 KiB is the largest that fits. WISP strings can be
larger in memory (the language caps them at 256 KiB), but nothing past
this limit can be persisted; the project store applies the same ceiling
to saved sources.

**Slot arithmetic.** A chain head keeps 4045 bytes of the value inline
(4096 minus its 51-byte header); each data slot carries up to 4081
bytes (4096 minus its 15-byte header). A maximum-size value therefore
needs 1 + ⌈61,496 / 4081⌉ = 17 slots.

**Capacity.** The 63-key rule is unchanged for new keys, but with
chains it is really a rule about slots: a new key is refused once 63 of
the 64 slots are occupied, and one key's chain can occupy many slots,
so a store can fill all 64 slots while holding far fewer than 63 keys.
An update then needs its replacement's slots free before it can commit
-- 1 for a single-slot value, up to 17 for a maximum-size chain -- and
fails with "not enough free slots" rather than overwriting anything.
`MAX_CHAINED_VALUE_LEN` is sized so that a maximum-size value and its
replacement always fit side by side (34 of the 64 slots) before the old
chain is retired, though other keys can still compete for the
remainder.

**Version 2 records on a version-3 disk.** A version-3 store's
superblock still says version 2, and its single-slot records are
bit-for-bit what version 2 wrote: a version-3 kernel reads, saves and
deletes them exactly as before, and the same is true of version-1
copies (see "Version 1"). The reverse is not symmetric. A
version-2-only kernel -- the previous release -- mounts the disk (its
superblock check still passes) and reads every single-slot record
normally, but it defines no states `3` or `4`, so by that release's own
rule a chain head or data slot "is corruption -- such a slot is left
alone and belongs to no key": chained keys are invisible to it (`load`
misses them, `keys` omits them), its reclamation never frees chain
data, and a save it performs over a chained key writes an ordinary copy
alongside a head it cannot see. Mixing the two releases over one disk
that holds chained values is therefore not supported: run a
version-2-only kernel only against disks whose values all fit in single
slots.

## Value encoding

A minimal type-tagged binary format: one tag byte, then a type-specific
payload. All multi-byte integers are little-endian. Tags `0`-`4` are
unchanged since version 1; tag `5` was added with WISP maps.

| Tag | WISP type | Payload |
| --- | --- | --- |
| `0` | `Nil` | (none) |
| `1` | `Bool` | 1 byte: `0` or `1` |
| `2` | `Int` | 8 bytes: `i64` |
| `3` | `Str` | 4 bytes (`u32` byte length) + that many UTF-8 bytes |
| `4` | `List` | 4 bytes (`u32` element count) + each element, recursively encoded the same way |
| `5` | `Map` | 4 bytes (`u32` entry count) + for each entry, in ascending key order, its key (an `Int` or `Str`, encoded as above) and then its value, recursively encoded the same way |

`List` and `Map` nesting is bounded by `wisp::value::MAX_VALUE_DEPTH` --
the same recursion guard `wisp::value::Value` already uses for
structural equality and display, reused here rather than inventing a
second, separate depth limit. Decoding rejects a list or map whose
claimed count is larger than could possibly fit in the remaining bytes
*before* looping over it, so a corrupt or truncated stored value can't
be walked as if it were trusted, well-formed input. A map's keys must
decode as `Int`s or `Str`s in strictly ascending order (all ints, by
value, before all strings, by byte) -- the only order the encoder writes
-- so a repeated or out-of-order key is reported as corrupt data rather
than silently merged.

List storage grows fallibly as elements are successfully decoded; the
decoder never reserves capacity directly from an untrusted element count.
This keeps nested malformed counts from multiplying allocations before
the truncated payload is rejected.

Adding the `Map` tag did not change the format version: the record
layout is the same, so a disk written with maps is still a version-2
disk, and nothing about the other keys on it changes. A kernel from
before maps reads every other key normally and reports a key holding a
map (or a list containing one) as unreadable -- "unrecognized value
type tag" -- rather than misreading it.

The encoding limit depends on which write path stores the value. An
encoding longer than 4047 bytes (`slot size - header size`) is rejected
by `save` outright, as soon as the encoder reaches that size -- never
truncated. `save_chained` runs the same bounded encoder against
`MAX_CHAINED_VALUE_LEN` (65,541) instead and fails past that with its
own explicit error -- also never truncated. The length stored in a
record's header is always the length of this whole encoding, whether
the value sits in one slot or seventeen.

### Worked example

`save("greeting", "hello world")` on a freshly formatted disk lands in
slot 0 (the first free slot) at generation 1, and slot 0's bytes look
like:

```
offset 0:        02                                   (state: single-slot copy)
offset 1..33:    "greeting" + 24 zero bytes            (key, zero-padded)
offset 33..37:   10 00 00 00                           (value length = 16)
offset 37..41:   45 13 c2 97                           (checksum, LE: FNV-1a/32 of bytes 0..37 and 41..65)
offset 41..49:   01 00 00 00 00 00 00 00               (generation = 1)
offset 49..65:   03 0b 00 00 00 68 65 6c 6c 6f 20 77 6f 72 6c 64
                 ^^ ^^^^^^^^^^^ ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
                 |  |           "hello world" (11 UTF-8 bytes)
                 |  string length = 11 (u32 LE)
                 tag 3 = Str
offset 65..4096: zero padding
```

`save("greeting", "hello again")` next writes generation 2 into slot 1
(the first free slot), commits it, and then zeroes slot 0's first
sector. `tests/ahci_test.py` checks exactly that against a real
(emulated) AHCI disk, and the host tests pin the bytes above.

A chained value: `save_chained("app.doc", <a 5000-character string>)`
on a freshly formatted disk writes two records. The encoding is 5,005
bytes (tag + 4-byte length + 5,000 string bytes) -- too big for one
slot -- so slot 0 becomes the chain head and slot 1 its only data slot
(5,005 − 4,045 = 960 bytes of overflow, one chunk):

```
slot 0 (chain head):
offset 0:        03                                   (state: chain head)
offset 1..33:    "app.doc" + 25 zero bytes             (key, zero-padded)
offset 33..37:   8d 13 00 00                           (total value length = 5005)
offset 37..41:   b5 76 1e f7                           (checksum, LE: FNV-1a/32 of bytes 0..37, bytes 41..51, and the whole 5005-byte encoding)
offset 41..49:   01 00 00 00 00 00 00 00               (generation = 1)
offset 49..51:   01 00                                 (first data slot = 1)
offset 51..4096: 03 8d 13 00 00 <4040 string bytes> + zero padding
                 ^^ ^^^^^^^^^^^ ^^^^^^^^^^^^^^^^^^^^
                 |  |           the first 4040 of the 5000 string bytes
                 |  string length = 5000 (u32 LE)
                 tag 3 = Str -- the encoding's first 4045 bytes, inline

slot 1 (chain data):
offset 0:        04                                   (state: chain data)
offset 1..9:     01 00 00 00 00 00 00 00               (head generation = 1)
offset 9..11:    00 00                                 (chunk index = 0)
offset 11..13:   ff ff                                 (next data slot: none -- last chunk)
offset 13..15:   c0 03                                 (chunk length = 960)
offset 15..975:  <the remaining 960 string bytes>
offset 975..4096: zero padding
```

`load("app.doc")` follows the head's first-data-slot pointer, checks
each data slot's head generation and chunk index against the chain it
is walking, reassembles the 5,005 bytes, and verifies the head's
checksum over the whole value before decoding it.

## Version 1

The v1.0.0 kernel wrote format version 1. Its slots differ from
version 2's in three ways: the state byte of an occupied slot is `1`;
there is no generation field, so the value starts at offset 41 (and may
be up to 4055 bytes); and the checksum covers the value bytes only. It
updated a key by overwriting its slot in place.

This driver mounts version-1 stores and reads them unchanged: a
version-1 copy counts as generation 0. The first save to one --
single-slot or chained, once it is known to have room -- rewrites the
superblock's version byte to `2` and flushes, before any version-2
copy exists; that single sector is the whole upgrade. Version-1 copies
already on the disk stay where they are and stay readable, and are
replaced copy-on-write like any other copy when their key is next
saved. `load`, `keys` and `delete` never upgrade (a free slot is the
same in both versions).

A version-1 kernel shown an upgraded disk reports it as unsupported and
leaves it alone, rather than misreading copies it does not understand.

Version 1 allowed all 64 slots to be used. On such a store there is no
free slot to write an update into, so `save` fails with an explanation
instead of falling back to an unsafe in-place write; deleting one key
makes room.

## Versioning

`FORMAT_VERSION` (currently `2`) is bumped only if this on-disk layout
ever changes in a way that isn't backward-compatible. Version 3 did not
bump it: the superblock and the single-slot layout it describes are
unchanged, and the chained record types identify themselves in their
own state bytes, so a version-3 store's superblock is a valid
version-2 superblock (what a version-2-only kernel then does with the
disk is described under "Chained values" above). `probe` treats a
superblock whose magic matches but whose version (or slot geometry) it
does not know as unsupported -- a disk it refuses to guess about, and
never writes to -- rather than attempting to reinterpret its bytes
under its own rules, which risks silently misreading real data as
something else.

- **Version 1** (v1.0.0): in-place updates, value-only checksum.
- **Version 2**: copy-on-write updates with generations; whole-copy
  checksum; header-only scans; 63-key capacity; `nil` deletes.
- **Version 3** (Horizon 3, H3-1): chained multi-slot records (state
  bytes `3` and `4`) up to `MAX_CHAINED_VALUE_LEN` (65,541 bytes);
  orphan chain-data reclamation; superblock version byte unchanged at
  `2`.

## What this format deliberately does not do

- **No wear leveling, no garbage collection beyond stale copies and
  orphaned chain data.** 64 fixed slots in 64 fixed locations is the
  entire allocation story; a value moves between slots on every update
  only because that is what copy-on-write needs.
- **Atomic per key, not across keys.** Each `save` or `delete` is
  atomic on its own. A script that saves two related keys can lose
  power between the two saves and find one updated and not the other;
  there are no multi-key transactions. (Put related values in one list
  under one key if they must change together.)
- **No partial updates to a large value.** A chained value is rewritten
  in full on every save -- all 17 slots of a maximum-size value, even
  if one byte changed. There is no delta encoding and no per-chunk
  update; the whole value moves copy-on-write, exactly as a small one
  does.
- **Durability needs a flush.** `save` reports success only after its
  commit flush (FLUSH CACHE EXT, or FLUSH CACHE). A device that has a
  write cache but supports neither command makes `save` fail rather
  than report a success it cannot back.
- **Torn sectors.** The analysis above assumes the device writes each
  512-byte sector all-or-nothing -- the property filesystems and
  databases conventionally rely on, though ATA itself does not spell
  out a guarantee for power loss. A sector torn in spite of that is
  caught by the checksum and reported as corruption.
- **No directory structure, no key namespacing.** Every key lives in
  one flat space, shared by every WISP script that ever runs
  `save()`/`load()` on a given machine's save disk.
