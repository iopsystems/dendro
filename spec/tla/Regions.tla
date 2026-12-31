------------------------------ MODULE Regions ------------------------------
(***************************************************************************)
(* v6 as fixed regions inside one file (docs/FORMAT-v6-regions.md, the     *)
(* design; "§R" sections are its): one writer process and reader processes *)
(* sharing one file divided into regions, with crashes, failed syncs and   *)
(* region reuse.                                                           *)
(*                                                                         *)
(* A region is a header slot (slot 0) and K record slots.  The header slot *)
(* holds 0 (zeros, torn, or anything that does not check) or a header id   *)
(* h; hi[h] holds what that header's bytes say (seq, role, prev_seq,       *)
(* prev_end, first_number, head_seq).  Role "H" is a head, "C" cold, "T" a *)
(* tombstone (Tomb), which is a free region.  A header id is fresh at      *)
(* every header write, tombstones included,                                *)
(* so it stands for (seq, nonce): two writes of one seq differ in h.       *)
(* A record slot holds 0 or a record id; rec[id] holds the record,         *)
(* including the header id it was written under (its seed, §R2.3).        *)
(*                                                                         *)
(* The seeded check is "a record checks only under the header it was       *)
(* written under" (Checks).  MutNoSeed drops the seed (any header);       *)
(* MutNoNonce seeds with seq only.                                         *)
(*                                                                         *)
(* Items are segment blobs or WAL rows, one per commit that adds one.  An  *)
(* item's location is <<seq, position, slot>>, the region's seq and the   *)
(* place of the record holding its bytes.  A catalog is a set of           *)
(* <<item, seq, position, slot>>.  Cleaning is a catalog-level move: a     *)
(* CarryRows commit ("R") restates an item in the head; a Blobs record     *)
(* ("B") copies it into a cold region and a MoveBlobs commit ("V") names  *)
(* the copy.  Retention is a drop ("K").                                   *)
(*                                                                         *)
(* README.md in this directory says what is abstracted away.              *)
(***************************************************************************)
EXTENDS Naturals, Integers, Sequences, FiniteSets, TLC

CONSTANTS
    NP,               \* positions (regions) the file may span
    K,                \* record slots per region (slot 1 is a head's Index)
    MaxRec,           \* record writes, the first Index included
    MaxHdr,           \* region header writes, the first included
    Readers,          \* reader processes
    Pub,              \* readers that keep the synced view (§R2.5), a subset
    MaxOps,           \* reader operations after the first open
    MaxCrash,         \* kills plus power losses
    MaxOpens,         \* writer opens after create
    PowerLoss,        \* a crash may lose unsynced slots and tear headers
    SyncFail,         \* a sync may fail (EIO)
    PageDrop,         \* a failed sync may drop dirty pages: still visible, never synced
    PunchFail,        \* a punch may fail (the region stays as it was)
    Clean,            \* cleaning: CarryRows, cold regions, Blobs, MoveBlobs
    Markers,          \* the writer appends sync markers
    Closes,           \* the writer may close (Index, Closed) and reopen
    MutNoSeed,        \* mutation: meta_crc is not seeded
    MutNoNonce,       \* mutation: meta_crc is seeded with seq only
    MutHdrAfterIndex, \* mutation: a region change writes the Index before the header
    MutNoBlobHdr,     \* mutation: a blob read does not read the header after the blob
    MutNoMetaReread,  \* mutation: open reads no header again after the metas (step 4's
                      \* header of a meta that does not check, and step 6)
    MutNoStep6,       \* mutation: open skips step 6 only
    MutEarlyFree,     \* mutation: a region is freed before the commit that frees it is durable
    FixFailedHold,    \* a region a failed commit names is not freed until the region
                      \* change that excludes that commit has completed (its Index synced)
    OpenPunchEarly,   \* round 1's writer open: it punches the unnamed regions before it
                      \* completes a change in progress (unsafe; reg_asis_open_punch)
    HoldToHeader,     \* round 1's weaker hold: released once the change's header is
                      \* synced (unsafe; reg_asis_hold_hdr)
    FixErrReread,     \* an error in open steps 3 to 5 reads the headers again first and
                      \* restarts if they changed
    FixRefreshProbe,  \* a refresh reads every header after every forward read, not only
                      \* when it found nothing new
    FixPrevEnd,       \* prev_end is the end of the last record whose sync returned, never
                      \* after an owed marker that no sync covered
    ProbeOff,         \* FixRefreshProbe's pieces left out, a subset of {"pass2" (the
                      \* second header pass), "len2" (the length again after the first
                      \* pass), "idxhdr" (a later head's header again after its Index),
                      \* "own" (the view's own header in the probe), "tail" (the view's
                      \* last record and what step 2 found, again after the probe)}
    PresentFirst,     \* §R8.2 step 5's order: present, then open again if a later head's
                      \* Index checks (otherwise: open again without presenting)
    MarkerDrop,       \* §R8.2 step 4: a marker past a later head's prev_end is dropped,
                      \* not a reason to open again
    TailSure,         \* the left region's records after prev_end no longer check once
                      \* the change completes: the tail punch does not fail.  A writer
                      \* that retries a failed punch, or overwrites those records, is
                      \* this only if it does so before it writes anything else (here
                      \* the punch is part of Switch's step)
    Restarts,         \* open restarts before Evicted (§R5 step 6 has eight)
    PunchLazy,        \* a punch reaches the disk at the next sync; a power loss before it
                      \* may undo it, slot by slot
    FixDropGone,      \* a record that no longer checks, with nothing after it, in a head
                      \* region whose header did not change is gone (a failed commit whose
                      \* pages were dropped), not damage
    Tomb,             \* round 5 (§R2.7, §R7.3): freeing writes a tombstone over the
                      \* header slot, syncs, then punches the rest; the header slot is
                      \* never punched.  Otherwise freeing punches the region whole.
    Probe5,           \* round 5's refresh probe (§R8.2): one length read, one pass, open
                      \* again on a head_seq above the view's h, or ("ipidx" not in
                      \* ProbeOff) on the in-progress change's Index now checking; then
                      \* the tail re-read ("tail")
    MutNoHeadSeq,     \* mutation: Probe5 without head_seq: only a head header above h
                      \* opens again (tombstones and cold headers say nothing)
    MutPunchFirst,    \* mutation: Tomb punches the rest before the tombstone's sync
    MutSeqNoTomb,     \* mutation: the next seq ignores tombstones (a tombstone does not
                      \* advance the counter; an open's next seq leaves them out)
    FixIPHdr,         \* Probe5: with the in-progress change's Index, read its header
                      \* again; open again if it is no longer the view's in-progress
                      \* header (the change completed and its region was freed).  One
                      \* atomic step with the Index read: it stands for the header
                      \* read again after the Index
    MixedRead,        \* round 6 (§R2.8): a header read that overlaps a write of the
                      \* block may return a mix, which does not check and equals no
                      \* other value (-h for the write of header h)
    Probe6,           \* round 6's probe (§R8.2 steps 3, 4 and 6): a read that does not
                      \* check and differs from the view's vector is read again, up to
                      \* ReReads times, then the refresh opens again; the gone checks
                      \* (a) and (b); the probe's values go into the view's vector
    ReReads,          \* Probe6: re-reads of a position before opening again (§R8.2: 3)
    MutReReadHdrOnly, \* mutation: Probe6 re-reads only where the view's vector held a
                      \* header that checks
    MutNoGoneA,       \* mutation: Probe6 without (a): the probe's value at the view's
                      \* head position, or its in-progress position, is not that header
    MutNoGoneB,       \* mutation: Probe6 without (b): a header or tombstone with seq v
                      \* or h and another nonce at any position
    FixIPHdr2,        \* round 7's fix for R1 in separate steps: read the in-progress
                      \* Index after the probe, then that position's header again; open
                      \* again if it changed (replaces FixIPHdr)
    MutIPHdrFirst,    \* mutation: FixIPHdr2 with the header read before the Index
    RetryIdx,         \* round 8 (§R6.3, §R6.4 step 1): a change's retry after its
                      \* header's sync returned writes and syncs its Index again, no
                      \* header; after a failed header write or sync, a new header (seq
                      \* one more, fresh nonce) at the same position.  A writer open
                      \* that finds a change in progress completes it at another
                      \* position (the lowest free, or growth) and holds the in-progress
                      \* one until a change completes.  Off: every retry writes a new
                      \* header at the same position (round 7)
    IdxSame,          \* RetryIdx's Index retry as round 8 words it: the attempt's Index
                      \* written again from memory, the same record (its high_seq
                      \* included, which may be stale); otherwise a new Index record
                      \* with the writer's current high_seq
    MutOpenReadBack,  \* mutation of RetryIdx's writer open: sync, read the in-progress
                      \* header back, and if it is the same continue from the Index at
                      \* the same position (a dropped page reads back the same)
    RetryMove,        \* the model's fix, with RetryIdx: a live writer's change whose
                      \* header write or sync failed is retried at another position too,
                      \* never over its own header; the position it leaves is held until
                      \* a change completes, then freed (a tombstone).  Without it a
                      \* header whose sync failed and that a later sync made durable is
                      \* overwritten (reg_r6_retry_r8)
    MutRetrySameMem,  \* mutation: a retry writes the change's last header again from
                      \* the writer's memory (same seq and nonce), then its Index
    HSBound,          \* an open carries the highest head_seq its vector held, and its
                      \* position: while that position holds the same value, a value
                      \* with head_seq up to that bound does not open again
    MutHSBNoPos,      \* mutation: HSBound applied without its position check
    MoveBack,         \* RetryMove, "For the model" item 18: "none"; "held" (mutation):
                      \* once two header attempts are held, a retry may take an earlier
                      \* attempt's held position, whatever its header block holds;
                      \* "gone" (experiment): only once that block reads a tombstone or
                      \* does not check (its page dropped and evicted)
    CapN,             \* item 19 (§R6.3 "The cap"): 0 is off; otherwise the writer stops
                      \* once the regions it left after a failure and the positions it
                      \* came to hold for failed header attempts, counted per handle,
                      \* exceed CapN
    MutFreeHeld,      \* mutation of item 19: a position held for a failed header attempt
                      \* may be freed (a tombstone) before the change completes
    MutOpenUnnamed,   \* item 17's third mutation: a writer open takes as free every
                      \* region its catalog does not name, but the base and the
                      \* in-progress position, a held cold region included
    Parts,            \* §R3.1: an Index may name parts, records in cold regions that
                      \* hold some of its catalog's entries, with dead marks
    MutPartNewest,    \* mutation: a part is live only while the newest Index in the
                      \* base's log names it (§R7.1 says any Index in that log)
    MutPartNoSync,    \* mutation: a part is not synced before the Index that names it
                      \* (the Index's own sync is the first to cover it)
    MutNoPartHold,    \* mutation: a failed Index does not hold its parts' regions (§R7.2)
    MutNoCloseHold,   \* mutation: MutNoPartHold for a close's Index only
    MutNoDead,        \* mutation: an Index leaves out the dead marks of its parts
    MutOpenKeepNoParts,\* mutation: the writer open's keep set leaves out the parts the
                      \* Index records in the base's log name (§R6.4)
    IdxHold,          \* §R7.2's Index hold for every reference: an open resolves the
                      \* catalog of every Index in the base's log (inline references and
                      \* its parts' live entries), not only the final catalog's; the live
                      \* writer keeps every region an Index in the base's log names until
                      \* the next region change completes; NamedDurably counts them
    MutNoIdxHold,     \* mutation of IdxHold: the live writer keeps no region for the
                      \* references of an Index in the base's log (it frees by the catalog)
    MutOpenNoIdxHold, \* mutation of IdxHold: a writer open keeps no region for the inline
                      \* references of an Index in the base's log (its parts' entries only)
    MutNoLogHold,     \* mutation of IdxHold: a log Index adds nothing to the live writer's
                      \* hold when its sync returns
    MutNoHfGuard,     \* mutation: no w.hf guard; after a failed header sync (RetryMove) the
                      \* writer may write parts before the retry
    TailLate          \* the left region's tail punch is not part of Switch's step: Switch
                      \* queues it (w.tq) and TailPunch issues it at any later idle (or
                      \* closed) writer state while the position holds the left header, as
                      \* the writer issues it after the next full sync (§R7.3).  A kill, a
                      \* power loss or a writer open loses the queue; a free of the
                      \* position drops its entry

ASSUME Pub \subseteq Readers
ASSUME K >= 2 /\ NP >= 1
ASSUME MoveBack \in {"none", "held", "gone"} /\ CapN \in Nat
ASSUME ~(TailLate /\ TailSure)

Pos == 0..NP-1
Slots == 0..K
RecSlots == 1..K
RESTARTS == Restarts
On(piece) == FixRefreshProbe /\ piece \notin ProbeOff
              /\ ~(Probe5 /\ piece \in {"pass2", "len2", "idxhdr", "own"})
Ops == {"C", "K", "R", "V"}   \* commits with operations
NoLoc == <<0, 0, 0>>
NoErr == <<"-", 0>>

Min(S) == CHOOSE x \in S : \A y \in S : x <= y
MaxOf(S) == CHOOSE x \in S : \A y \in S : y <= x

NullHdr == [p |-> 0, seq |-> 0, role |-> "-", ps |-> 0, pe |-> 0, fn |-> 0, hs |-> 0]
NullRec == [h |-> 0, seq |-> 0, p |-> 0, k |-> 0, num |-> 0, kind |-> "-", x |-> 0,
            to |-> NoLoc, cat |-> {}, high |-> 0, pt |-> {}, dead |-> {}, full |-> {}]

VARIABLES
    cells, dcells,    \* what a read sees now; what survives a power loss
    nreg, dnreg,      \* the file's length in regions
    dropped,          \* <<position, slot, value>> a failed sync dropped: visible, not synced
                      \* by later syncs while the slot still holds that value
    rec, nextR, hi, nextH,
    synced,           \* record ids a successful sync made durable
    w,                \* the writer
    g,                \* ghosts for the writer-side invariants
    rd,               \* each reader's operation in progress
    view,             \* each reader's view
    rres, rbad, rbq, rops,
    rseen,            \* logs the file had during each reader's operation
    rchg,             \* the file changed during the reader's operation
    rmv,              \* positions whose header changed since the reader's view was taken
    hw                \* MixedRead: <<position, header, old value>> of the header write
                      \* in progress, from its step to the writer's next step; or <<>>

fileVars == <<cells, dcells, nreg, dnreg, dropped>>
tabVars == <<rec, nextR, hi, nextH, synced>>
rVars == <<rd, view, rres, rbad, rbq, rops, rseen, rchg, rmv>>
vars == <<fileVars, tabVars, w, g, rVars, hw>>

(* A header slot read as h <= 0 does not check: 0 is zeros or a torn     *)
(* block, -h a mixed read of the write of header h (MixedRead).            *)
THS(T, h) == IF h <= 0 THEN 0 ELSE T.hi[h].seq
THRole(T, h) == IF h <= 0 THEN "-" ELSE T.hi[h].role

-----------------------------------------------------------------------------
(* The seeded check (§R2.3). *)

TChecks(T, id, h) ==
    IF MutNoSeed THEN TRUE
    ELSE IF MutNoNonce THEN T.rec[id].seq = T.hi[h].seq
    ELSE T.rec[id].h = h

TRecOK(T, c, p, k, h) == k \in RecSlots /\ h # 0 /\ c[p][k] # 0 /\ TChecks(T, c[p][k], h)

(* §2.4's lost-marker rule needs the span's length: the record the writer *)
(* wrote at that slot, under this header, numbered n, is a marker.        *)
TMarkerSized(T, p, k, n, h) ==
    \E id \in 1..(T.nextR - 1) : /\ T.rec[id].p = p /\ T.rec[id].k = k /\ T.rec[id].num = n
                               /\ T.rec[id].kind = "M" /\ TChecks(T, id, h)

(* One step of a forward read after record `last`, at slot k, limit lim   *)
(* (the last slot the read may take).                                     *)
TFwd(T, c, p, h, k, lim, last) ==
    IF k > lim THEN [t |-> "end", id |-> 0, next |-> k]
    ELSE IF TRecOK(T, c, p, k, h) /\ T.rec[c[p][k]].num = T.rec[last].num + 1
    THEN [t |-> "rec", id |-> c[p][k], next |-> k + 1]
    ELSE IF /\ Markers /\ T.rec[last].kind \in Ops /\ k + 1 <= lim
            /\ TRecOK(T, c, p, k + 1, h) /\ T.rec[c[p][k + 1]].num = T.rec[last].num + 2
            /\ TMarkerSized(T, p, k, T.rec[last].num + 1, h)
    THEN [t |-> "rec", id |-> c[p][k + 1], next |-> k + 2]
    ELSE [t |-> "end", id |-> 0, next |-> k]

RECURSIVE TWalk(_, _, _, _, _, _, _)
TWalk(T, c, p, h, k, lim, ids) ==
    LET s == TFwd(T, c, p, h, k, lim, ids[Len(ids)]) IN
    IF s.t = "rec" THEN TWalk(T, c, p, h, s.next, lim, Append(ids, s.id))
    ELSE [ids |-> ids, end |-> k]

-----------------------------------------------------------------------------
(* Catalogs. *)

TLoc(T, id) == <<T.rec[id].seq, T.rec[id].p, T.rec[id].k>>
Without(cat, x) == {e \in cat : e[1] # x}
Has(cat, x) == \E e \in cat : e[1] = x
Moved(cat, x, l) == IF Has(cat, x) THEN Without(cat, x) \cup {<<x, l[1], l[2], l[3]>>} ELSE cat
Items(cat) == {e[1] : e \in cat}
LocOf(cat, x) == CHOOSE e \in cat : e[1] = x

(* Parts (§R3.1).  A part is a record of kind "P" in a cold region; its   *)
(* cat holds catalog entries and never changes.  An Index record's cat is *)
(* its inline entries, pt the parts it names and dead its dead marks,     *)
(* <<part, entry>>; the catalog it states is its inline entries with each *)
(* part's entries whose mark is clear.  full is a ghost: the catalog the   *)
(* writer meant it to state (NoRevived).  Without Parts, pt, dead and full *)
(* are empty and an Index states its cat.                                  *)
TIdxCat(T, r) == r.cat \cup UNION {{e \in T.rec[pid].cat : <<pid, e>> \notin r.dead} : pid \in r.pt}
TPartsOf(T, ids) == UNION {T.rec[ids[i]].pt : i \in 1..Len(ids)}
(* The references of every Index in a log: the catalog each states, its   *)
(* inline entries and its parts' live entries (a dead entry is not a       *)
(* reference, §R3.1).                                                      *)
TIdxRefs(T, ids) == UNION {IF T.rec[ids[i]].kind = "I" THEN TIdxCat(T, T.rec[ids[i]]) ELSE {} :
                             i \in 1..Len(ids)}

TApply(T, cat, id) ==
    LET r == T.rec[id] IN
    CASE r.kind = "I" -> TIdxCat(T, r)
      [] r.kind = "C" -> cat \cup {<<id, r.seq, r.p, r.k>>}
      [] r.kind = "K" -> Without(cat, r.x)
      [] r.kind = "R" -> Moved(cat, r.x, TLoc(T, id))
      [] r.kind = "V" -> Moved(cat, r.x, r.to)
      [] OTHER -> cat

RECURSIVE TFold(_, _, _, _)
TFold(T, cat, ids, i) == IF i > Len(ids) THEN cat ELSE TFold(T, TApply(T, cat, ids[i]), ids, i + 1)
TCatOf(T, ids) == TFold(T, {}, ids, 1)

(* The catalog the writer meant: each Index states its full catalog. *)
TGApply(T, cat, id) == IF T.rec[id].kind = "I" THEN T.rec[id].full ELSE TApply(T, cat, id)
RECURSIVE TGFold(_, _, _, _)
TGFold(T, cat, ids, i) == IF i > Len(ids) THEN cat ELSE TGFold(T, TGApply(T, cat, ids[i]), ids, i + 1)

(* The items a commit touches, for the durability ghost. *)
TTouch(T, id) == IF T.rec[id].kind = "C" THEN {id}
             ELSE IF T.rec[id].kind \in {"K", "R", "V"} THEN {T.rec[id].x} ELSE {}

(* The bytes at a slot are item x's (a blob's CRC is not seeded, §R2.3). *)
TBlobIs(T, c, p, k, x) == c[p][k] # 0 /\ T.rec[c[p][k]].kind \in {"C", "R", "B"}
                      /\ (IF T.rec[c[p][k]].kind = "C" THEN c[p][k] ELSE T.rec[c[p][k]].x) = x

-----------------------------------------------------------------------------
(* §R5 over a file nothing changes: what an open of the file, frozen at    *)
(* this instant, returns.  Used for the writer's open (it holds the lock)  *)
(* and as the reference the readers' views are compared with.             *)

THeads(T, c, L) == {p \in 0..(L - 1) : THRole(T, c[p][0]) = "H"}
TNewest(T, c, L) == CHOOSE p \in THeads(T, c, L) : \A q \in THeads(T, c, L) : THS(T, c[q][0]) <= THS(T, c[p][0])
TIndexOK(T, c, p, h) == TRecOK(T, c, p, 1, h) /\ T.rec[c[p][1]].kind = "I" /\ T.rec[c[p][1]].num = T.hi[h].fn
TPrevOf(T, c, L, h) == {q \in 0..(L - 1) : THRole(T, c[q][0]) = "H" /\ THS(T, c[q][0]) = T.hi[h].ps}

Bad == [t |-> "corrupt", base |-> 0, bh |-> 0, ids |-> <<>>, end |-> 0, ip |-> -1, cat |-> {}]

TStaticCore(T, c, L) ==
    IF THeads(T, c, L) = {} THEN Bad ELSE
    LET n == TNewest(T, c, L)
        h == c[n][0] IN
    IF TIndexOK(T, c, n, h)
    THEN LET wk == TWalk(T, c, n, h, 2, K, <<c[n][1]>>) IN
         [t |-> "log", base |-> n, bh |-> h, ids |-> wk.ids, end |-> wk.end, ip |-> -1,
          cat |-> {}]
    ELSE IF \E k \in 2..K : TRecOK(T, c, n, k, h) THEN Bad
    ELSE IF TPrevOf(T, c, L, h) = {} THEN Bad
    ELSE LET q == Min(TPrevOf(T, c, L, h))
             hq == c[q][0] IN
         IF ~TIndexOK(T, c, q, hq) THEN Bad
         ELSE LET wk == TWalk(T, c, q, hq, 2, T.hi[h].pe - 1, <<c[q][1]>>) IN
              IF wk.end # T.hi[h].pe THEN Bad
              ELSE [t |-> "log", base |-> q, bh |-> hq, ids |-> wk.ids, end |-> wk.end,
                    ip |-> n, cat |-> {}]

(* Steps 4 and 5: every item lies in a region whose header holds its seq;  *)
(* a record in a head region checks under it.                              *)
TItemOK(T, c, L, e) ==
    LET p == e[3] IN
    /\ p < L /\ c[p][0] # 0 /\ THS(T, c[p][0]) = e[2] /\ THRole(T, c[p][0]) # "T"
    /\ (THRole(T, c[p][0]) = "H" => TRecOK(T, c, p, e[4], c[p][0]))

(* Steps 4 and 5 for a part: its region's header holds its seq, as a cold *)
(* region, and its slot holds it (a part's CRC, like a blob's, is not      *)
(* seeded: the bytes are the part's or not).                               *)
TPartOK(T, c, L, pid) == LET q == T.rec[pid] IN
                         /\ q.p < L /\ THS(T, c[q.p][0]) = q.seq /\ THRole(T, c[q.p][0]) = "C"
                         /\ c[q.p][q.k] = pid

TStaticOpen(T, c, L) ==
    LET s == TStaticCore(T, c, L) IN
    IF s.t # "log" THEN Bad
    ELSE LET cat == TCatOf(T, s.ids) IN
         IF /\ \A e \in cat : TItemOK(T, c, L, e)
            /\ \A pid \in TPartsOf(T, s.ids) : TPartOK(T, c, L, pid)
            \* IdxHold: every reference of every Index in the log (§R5 step 4).
            /\ IdxHold => \A e \in TIdxRefs(T, s.ids) : TItemOK(T, c, L, e)
         THEN [s EXCEPT !.t = "opened", !.cat = cat] ELSE Bad

(* The next seq (§R8.3): above every header and tombstone in the vector  *)
(* and every Index's high_seq (MutSeqNoTomb: tombstones left out).        *)
THighSeq(T, c, L, ids) ==
    MaxOf({THS(T, c[p][0]) : p \in {q \in 0..(L - 1) : ~(MutSeqNoTomb /\ THRole(T, c[q][0]) = "T")}}
          \cup {T.rec[ids[i]].high : i \in 1..Len(ids)} \cup {0})
(* The highest head_seq in the vector: a writer open starts from it (§R2.7). *)
(* Across a crash a seq can be issued again (§R8.3): a header whose sync    *)
(* failed, whose page was dropped and evicted, is in neither the vector nor *)
(* any Index's high_seq.  A reader may have taken that header as its view's *)
(* change in progress, so its h is that seq; the reopened writer's next     *)
(* head can carry the same seq, and a head_seq equal to h opens nothing.    *)
(* The in-progress position then no longer holds the view's header (the     *)
(* page was evicted), which FixIPHdr catches wherever the new head lands.  *)
(* This is argued, not shown: reg_tomb_ipdrop (two positions, so the new   *)
(* head lands there) found no violation to the depth it reached, and no    *)
(* config was seen to reach the reissue.                                   *)
THighHead(T, c, L) == MaxOf({IF c[p][0] = 0 THEN 0 ELSE T.hi[c[p][0]].hs : p \in 0..(L - 1)} \cup {0})

(* The logs a reader may present: <<catalog, last commit with operations, *)
(* whole log>> for the log and each of its prefixes.                     *)
TLastOp(T, ids, j) == LET ks == {i \in 1..j : T.rec[ids[i]].kind \in Ops} IN
                  IF ks = {} THEN 0 ELSE ids[MaxOf(ks)]
TEntries(T, s) == IF s.t # "opened" THEN {}
              ELSE {<<TCatOf(T, SubSeq(s.ids, 1, j)), TLastOp(T, s.ids, j), j = Len(s.ids)>> :
                      j \in 1..Len(s.ids)}


(* The tables a reading needs: the record and header tables now, or as a step leaves them. *)
Tb == [rec |-> rec, hi |-> hi, nextR |-> nextR]
TbNext == [rec |-> rec', hi |-> hi', nextR |-> nextR']

HS(h) == THS(Tb, h)
HRole(h) == THRole(Tb, h)
Checks(id, h) == TChecks(Tb, id, h)
RecOK(c, p, k, h) == TRecOK(Tb, c, p, k, h)
MarkerSized(p, k, n, h) == TMarkerSized(Tb, p, k, n, h)
Fwd(c, p, h, k, lim, last) == TFwd(Tb, c, p, h, k, lim, last)
Walk(c, p, h, k, lim, ids) == TWalk(Tb, c, p, h, k, lim, ids)
Loc(id) == TLoc(Tb, id)
Apply(cat, id) == TApply(Tb, cat, id)
Fold(cat, ids, i) == TFold(Tb, cat, ids, i)
CatOf(ids) == TCatOf(Tb, ids)
GFold(cat, ids, i) == TGFold(Tb, cat, ids, i)
GCatOf(ids) == TGFold(Tb, {}, ids, 1)
PartsOf(ids) == TPartsOf(Tb, ids)
IdxRefs(ids) == TIdxRefs(Tb, ids)
PartOK(c, L, pid) == TPartOK(Tb, c, L, pid)
Touch(id) == TTouch(Tb, id)
BlobIs(c, p, k, x) == TBlobIs(Tb, c, p, k, x)
Heads(c, L) == THeads(Tb, c, L)
Newest(c, L) == TNewest(Tb, c, L)
IndexOK(c, p, h) == TIndexOK(Tb, c, p, h)
PrevOf(c, L, h) == TPrevOf(Tb, c, L, h)
StaticCore(c, L) == TStaticCore(Tb, c, L)
ItemOK(c, L, e) == TItemOK(Tb, c, L, e)
StaticOpen(c, L) == TStaticOpen(Tb, c, L)
HighSeq(c, L, ids) == THighSeq(Tb, c, L, ids)
HighHead(c, L) == THighHead(Tb, c, L)
LastOp(ids, j) == TLastOp(Tb, ids, j)
Entries(s) == TEntries(Tb, s)
SeenNow == Entries(StaticOpen(cells, nreg))
SeenNext == TEntries(TbNext, TStaticOpen(TbNext, cells', nreg'))
DurOpen == StaticOpen(dcells, dnreg)

-----------------------------------------------------------------------------
(* Ghost bookkeeping. *)

(* g.expect: the catalog the writer's open found, with every acknowledged *)
(* commit since applied.  g.unsure: items a commit touched whose sync did  *)
(* not return.                                                             *)
DurOK(cat) == \A x \in (Items(cat) \cup Items(g.expect)) \ g.unsure :
                  /\ Has(cat, x) <=> Has(g.expect, x)
                  /\ Has(cat, x) => LocOf(cat, x) = LocOf(g.expect, x)

Busy(r) == rd[r].pc # "idle"

(* Every change to the file updates these. *)
Observe ==
    LET cl == IF \E r \in Readers : Busy(r) THEN SeenNext ELSE {} IN
    /\ rseen' = [r \in Readers |-> IF Busy(r) THEN rseen[r] \cup cl ELSE rseen[r]]
    /\ rchg' = [r \in Readers |-> rchg[r] \/ (Busy(r) /\ (cells' # cells \/ nreg' # nreg))]
    /\ rmv' = [r \in Readers |-> rmv[r] \cup {p \in Pos : cells'[p][0] # cells[p][0]}]

(* No region a durable catalog names, nor the durable log's base, is      *)
(* punched or given a new header (PunchSafe).                              *)
(* With Parts, a part an Index in the durable log names counts too; with  *)
(* IdxHold, every reference of an Index in that log.                       *)
NamedDurably(p) == LET d == DurOpen IN
                   d.t = "opened" /\ \/ p = d.base
                                     \/ \E e \in d.cat : e[3] = p
                                     \/ \E pid \in PartsOf(d.ids) : rec[pid].p = p
                                     \/ IdxHold /\ \E f \in IdxRefs(d.ids) : f[3] = p

-----------------------------------------------------------------------------
(* Syncs. *)

Dirty == {d \in Pos \X Slots : cells[d[1]][d[2]] # dcells[d[1]][d[2]]}

Dropped(p, s) == <<p, s, cells[p][s]>> \in dropped

SyncedCells == [p \in Pos |-> [s \in Slots |->
                   IF Dropped(p, s) THEN dcells[p][s] ELSE cells[p][s]]]

(* A sync returns: every dirty slot not dropped is durable. *)
SyncRest ==
    /\ dnreg' = nreg
    /\ synced' = synced \cup ({SyncedCells[p][s] : p \in Pos, s \in RecSlots} \ {0})
    /\ dropped' = {d \in dropped : cells[d[1]][d[2]] = d[3]}
SyncOK == dcells' = SyncedCells /\ SyncRest

(* A sync fails: nothing new is durable; with PageDrop, the dirty slots    *)
(* written since the last sync may be dropped (clean but never written,    *)
(* §7).  A punch is not a dirty page: it stays visible.                     *)
SyncBad ==
    /\ SyncFail
    /\ UNCHANGED <<dcells, dnreg, synced>>
    /\ \/ UNCHANGED dropped
       \/ PageDrop /\ Dirty # {}
          /\ dropped' = {d \in dropped : cells[d[1]][d[2]] = d[3]}
                        \cup {<<d[1], d[2], cells[d[1]][d[2]]>> :
                                 d \in {d \in Dirty : cells[d[1]][d[2]] # 0}}

-----------------------------------------------------------------------------
NoA == [pc |-> "idle", op |-> "-", x |-> 0, L |-> 0, i |-> 0,
        vec |-> [p \in Pos |-> 0], vec2 |-> [p \in Pos |-> 0], L2 |-> 0,
        n |-> 0, base |-> 0, bh |-> 0, lim |-> 0, k |-> 0, ids |-> <<>>, ip |-> -1,
        todo |-> {}, restarts |-> 0, pvec |-> <<0, [p \in Pos |-> 0]>>, perr |-> NoErr,
        err |-> NoErr, crc |-> FALSE, ex |-> {}, pass2 |-> FALSE, cut |-> 0,
        after |-> FALSE, lk |-> 0, dh |-> {}, ipd |-> FALSE, rr |-> 0, ipok |-> FALSE, pts |-> {}]
NoView == [ok |-> FALSE, base |-> 0, bh |-> 0, k |-> 0, lastId |-> 0,
           cat |-> {}, vec |-> [p \in Pos |-> 0], hh |-> 0, ip |-> -1, ih |-> 0,
           hb |-> 0, hbp |-> -1, hbv |-> 0, pts |-> {}, gcat |-> {}]

Init ==
    /\ cells = [p \in Pos |-> [s \in Slots |-> IF p = 0 /\ s \in {0, 1} THEN 1 ELSE 0]]
    /\ dcells = cells
    /\ nreg = 1 /\ dnreg = 1 /\ dropped = {}
    /\ hi = [h \in 1..MaxHdr |-> IF h = 1 THEN [p |-> 0, seq |-> 1, role |-> "H", ps |-> 0,
                                                pe |-> 0, fn |-> 1, hs |-> 1]
                                    ELSE NullHdr]
    /\ nextH = 2
    /\ rec = [id \in 1..MaxRec |-> IF id = 1 THEN [h |-> 1, seq |-> 1, p |-> 0, k |-> 1, num |-> 1,
                                                    kind |-> "I", x |-> 0, to |-> NoLoc,
                                                    cat |-> {}, high |-> 1, pt |-> {},
                                                    dead |-> {}, full |-> {}]
                                   ELSE NullRec]
    /\ nextR = 2
    /\ synced = {1}
    /\ w = [pc |-> "idle", op |-> "-", cur |-> 0, p |-> 0, h |-> 1, k |-> 2, good |-> 2,
            num |-> 1, gnum |-> 1, ab |-> FALSE, cat |-> {}, use |-> {0}, n |-> -1, nh |-> 0,
            c |-> -1, ch |-> 0, ck |-> 0, copy |-> {}, high |-> 1, mark |-> FALSE, held |-> {},
            hhs |-> 1, tp |-> -1, hok |-> FALSE, hp |-> {}, fl |-> 0,
            pt |-> {}, pq |-> 0, rq |-> 0, lp |-> {}, li |-> {}, hf |-> FALSE, tq |-> {}]
    /\ g = [expect |-> {}, unsure |-> {}, refused |-> FALSE, durBad |-> FALSE,
            punchBad |-> FALSE, crashes |-> 0, opens |-> 0, capped |-> FALSE,
            fidx |-> {}, adopted |-> FALSE, okp |-> FALSE, oh |-> 0, oseq |-> 0,
            odur |-> FALSE]
    /\ rd = [r \in Readers |-> NoA]
    /\ view = [r \in Readers |-> NoView]
    /\ rres = [r \in Readers |-> "-"]
    /\ rbad = [r \in Readers |-> {}]
    /\ rbq = [r \in Readers |-> FALSE]
    /\ rops = [r \in Readers |-> MaxOps]
    /\ rseen = [r \in Readers |-> {}]
    /\ rchg = [r \in Readers |-> FALSE]
    /\ rmv = [r \in Readers |-> {}]
    /\ hw = <<>>

-----------------------------------------------------------------------------
(* The writer.  Every writer step ends with HWNext. *)

(* MixedRead: a writer step that writes a header slot opens the window   *)
(* in which a read of it may return a mix; any other writer step (and an   *)
(* eviction) closes it.  A punch, a power loss and an eviction write no    *)
(* header (their new value is 0 or the durable one).                       *)
HdrW == {p \in Pos : cells'[p][0] \notin {cells[p][0], 0} /\ cells'[p][0] # dcells'[p][0]}
HWNext == hw' = IF MixedRead /\ HdrW # {}
                THEN LET p == CHOOSE p \in HdrW : TRUE IN <<p, cells'[p][0], cells[p][0]>>
                ELSE <<>>


UnchRd == UNCHANGED <<rd, view, rres, rbad, rbq, rops>>

Live == w.pc \notin {"down", "refused", "closed"}
FreePos == {p \in 0..(nreg - 1) : p \notin w.use}
NeedChange == w.ab \/ w.k > K

(* RetryMove (§R6.3, "The header's write or sync"; §R6.4 step 1).  w.hp: *)
(* the positions held for the change's header attempts (a failed header   *)
(* write or sync, and a writer open's in-progress position), a subset of  *)
(* w.held.  While the writer holds one, the change's next header goes to  *)
(* the lowest free position the writer does not hold whose header block   *)
(* is a tombstone or does not check, else to growth.  The live writer's    *)
(* free set is its own (FreePos); after a writer open it is the open's,    *)
(* which already leaves out every region whose header checks.  A first     *)
(* attempt takes the lowest free position whatever its block holds (§R6.3  *)
(* step 1, §R7.3: a region whose tombstone failed reads its old header).   *)
HdrFree(p) == cells[p][0] = 0 \/ HRole(cells[p][0]) = "T"
HdrMoved == RetryMove /\ w.hp # {}
ChangePos == IF HdrMoved /\ ~MutOpenUnnamed THEN {p \in FreePos : HdrFree(p)} ELSE FreePos
(* MoveBack: an earlier held attempt's position (not the latest attempt's). *)
LastHdrPos == hi[MaxOf({x \in 1..(nextH - 1) : hi[x].role = "H" /\ hi[x].p \in w.hp})].p
BackPos == IF MoveBack = "none" \/ ~HdrMoved \/ Cardinality(w.hp) < 2 THEN {}
           ELSE {p \in w.hp \ {LastHdrPos} : MoveBack = "held" \/ HdrFree(p)}
NewPos == (IF ChangePos = {} THEN {} ELSE {Min(ChangePos)}) \cup BackPos
(* The cap (§R6.3): one more region left after a failure or position held. *)
Fl1 == IF CapN > 0 THEN w.fl + 1 ELSE w.fl
Capped == CapN > 0 /\ w.fl > CapN

NewRec(h, p, k, num, kind, x, to, cat, high) ==
    [h |-> h, seq |-> hi[h].seq, p |-> p, k |-> k, num |-> num, kind |-> kind, x |-> x,
     to |-> to, cat |-> cat, high |-> high, pt |-> {}, dead |-> {}, full |-> {}]

(* Parts (§R3.1, §R7.1).  w.pt: the parts the writer's next Index names,  *)
(* before those whose every entry is dead are left out; w.pq: a part      *)
(* written and synced that no Index whose sync returned names yet (at most *)
(* one), in the open cold region; w.rq: the part it replaces (§R7.4 step  *)
(* 5), or 0; w.lp: the parts an Index in the base's log names, whose sync *)
(* returned (live, §R7.1).  w.pt less w.pq is a subset of w.lp, so Free   *)
(* keeps the regions of w.lp, and the open cold region holds w.pq.  w.li: *)
(* the regions an Index in the base's log names an entry in (inline or    *)
(* through a part), kept until a region change completes (§R7.2's Index  *)
(* hold).  A writer open sets it (§R6.4, §R7.2).  With IdxHold the live   *)
(* writer keeps it too: a region change sets it to what the new Index    *)
(* names, and an Index in the log or a close's adds what it names once    *)
(* its sync returns.  The close's addition changes nothing here: Free     *)
(* needs the writer idle (or syncing), and a closed writer's next step is *)
(* a writer open, which sets w.li again, or a power loss.                 *)
(* Without IdxHold a region change empties                                *)
(* it and the live writer frees by the catalog (§R7.1).  An Index whose  *)
(* sync failed adds nothing: until the change that excludes it completes, *)
(* the writer commits nothing, so its catalog is w.cat, which Free keeps   *)
(* (HoldKept checks this).                                                 *)
PartRegs(P) == {rec[pid].p : pid \in P}
RefRegs(r) == {e[3] : e \in TIdxCat(Tb, r)}
LiAdd(r) == IF IdxHold /\ ~MutNoIdxHold THEN w.li \cup RefRegs(r) ELSE w.li
InPart == UNION {rec[pid].cat : pid \in w.pt}
(* An Index's record: the parts with a live entry, each entry of theirs    *)
(* that the catalog no longer holds marked dead (dropped, or moved: the   *)
(* moved entry's new location is then inline), and inline what no part   *)
(* holds.  MutNoDead leaves the marks out.                                  *)
IdxRec(h, seq, p, k, num, high) ==
    LET nm == {pid \in w.pt : rec[pid].cat \cap w.cat # {}} IN
    [h |-> h, seq |-> seq, p |-> p, k |-> k, num |-> num, kind |-> "I", x |-> 0, to |-> NoLoc,
     cat |-> w.cat \ UNION {rec[pid].cat : pid \in nm}, high |-> high, pt |-> nm,
     dead |-> IF MutNoDead THEN {}
              ELSE UNION {{<<pid, e>> : e \in rec[pid].cat \ w.cat} : pid \in nm},
     full |-> IF Parts THEN w.cat ELSE {}]
(* A pending part's cold region closed before an Index named it: it is    *)
(* not named, and the part it replaced is named again.                     *)
Unpend(w1) == IF w.pq = 0 THEN w1
              ELSE [w1 EXCEPT !.pt = (w.pt \ {w.pq}) \cup (IF w.rq # 0 THEN {w.rq} ELSE {}),
                              !.pq = 0, !.rq = 0]
(* A failed Index holds the regions of its parts (§R7.2) until the region *)
(* change that excludes it completes; g.fidx records it for the witness.  *)
HoldParts(nm) == IF MutNoPartHold THEN w.held ELSE w.held \cup PartRegs(nm)
FailIdx(id) == IF rec[id].pt # {} THEN g.fidx \cup {id} ELSE g.fidx

(* §R6.2: append a record to the head region; its sync follows.  After a   *)
(* commit with operations the only record written is its marker.           *)
WriteRec(kind, x, to) ==
    /\ w.pc = "idle" /\ nextR <= MaxRec
    /\ ~NeedChange /\ w.n = -1 /\ ~(Markers /\ w.mark)
    /\ LET id == nextR IN
       /\ rec' = [rec EXCEPT ![id] = NewRec(w.h, w.p, w.k, w.num + 1, kind,
                                            IF kind = "C" THEN id ELSE x, to, {}, 0)]
       /\ nextR' = id + 1
       /\ cells' = [cells EXCEPT ![w.p][w.k] = id]
       /\ w' = [w EXCEPT !.pc = "sync", !.op = kind, !.cur = id]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

AddItem == WriteRec("C", 0, NoLoc)
DropItem(x) == Has(w.cat, x) /\ WriteRec("K", x, NoLoc)
CarryItem(x) == Clean /\ Has(w.cat, x) /\ LocOf(w.cat, x)[3] # w.p /\ WriteRec("R", x, NoLoc)
MoveItem(cp) == Clean /\ cp \in w.copy /\ Has(w.cat, cp[1])
                /\ WriteRec("V", cp[1], <<cp[2], cp[3], cp[4]>>)

(* A sync marker after a commit's sync returned; no sync of its own. *)
Marker ==
    /\ Markers /\ w.mark /\ w.pc = "idle" /\ ~NeedChange /\ w.n = -1 /\ nextR <= MaxRec
    /\ LET id == nextR IN
       /\ rec' = [rec EXCEPT ![id] = NewRec(w.h, w.p, w.k, w.num + 1, "M", 0, NoLoc, {}, 0)]
       /\ nextR' = id + 1
       /\ cells' = [cells EXCEPT ![w.p][w.k] = id]
       /\ w' = [w EXCEPT !.k = w.k + 1, !.good = IF FixPrevEnd THEN w.good ELSE w.k + 1,
                         !.num = w.num + 1, !.gnum = IF FixPrevEnd THEN w.gnum ELSE w.num + 1,
                         !.mark = FALSE]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

CommitSyncOK ==
    /\ w.pc = "sync"
    /\ SyncOK
    /\ LET id == w.cur IN
       /\ w' = [w EXCEPT !.pc = "idle", !.k = w.k + 1, !.good = w.k + 1, !.num = w.num + 1,
                         !.gnum = w.num + 1,
                         !.cat = Apply(w.cat, id), !.mark = Markers,
                         !.copy = IF rec[id].kind = "V"
                                  THEN {cp \in w.copy : cp[1] # rec[id].x} ELSE w.copy]
       /\ g' = [g EXCEPT !.expect = Apply(g.expect, id), !.unsure = g.unsure \ Touch(id)]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* §R6.4: the writer does not write or sync in the region again; the next *)
(* commit changes region first.  A failed MoveBlobs stops the cleaning and *)
(* closes the cold region (§R7.4); w.held records the region it named.    *)
CommitSyncBad ==
    /\ w.pc = "sync"
    /\ SyncBad
    /\ LET id == w.cur
           mv == rec[id].kind = "V" IN
       /\ LET w1 == [w EXCEPT !.pc = "idle", !.k = w.k + 1, !.ab = TRUE, !.fl = Fl1,
                              !.c = IF mv THEN -1 ELSE w.c,
                              !.copy = IF mv THEN {} ELSE w.copy,
                              !.held = IF mv THEN w.held \cup {rec[id].to[2]} ELSE w.held] IN
          w' = IF mv THEN Unpend(w1) ELSE w1
       /\ g' = [g EXCEPT !.unsure = g.unsure \cup Touch(id)]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* §R7.3: extend the file by one region; its header is written later. *)
Grow ==
    /\ Live /\ w.pc = "idle" /\ nreg < NP
    /\ \/ NeedChange /\ w.n = -1 /\ ChangePos = {}
       \/ (Clean \/ Parts) /\ w.c = -1 /\ FreePos = {}
    /\ nreg' = nreg + 1
    /\ UNCHANGED <<cells, dcells, dnreg, dropped, tabVars, w, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* §R6.3 step 2: the new head's header, at the change's position or the   *)
(* lowest free one.  MutHdrAfterIndex writes the Index first.             *)
(* MutRetrySameMem: the change's last head header written at its position *)
(* (a head above the base's seq), from the attempt before or the one the   *)
(* writer's open found in progress, written again from memory over         *)
(* whatever the page cache holds there now (an evicted page holds the      *)
(* durable bytes).                                                         *)
RetryHdr == IF MutRetrySameMem /\ ~MutHdrAfterIndex /\ w.n # -1
            THEN LET C == {x \in 1..(nextH - 1) : hi[x].p = w.n /\ hi[x].role = "H"
                                                 /\ hi[x].seq > HS(w.h)} IN
                 IF C = {} THEN 0 ELSE MaxOf(C)
            ELSE 0

StartRetry ==
    /\ w.pc = "idle" /\ NeedChange /\ RetryHdr # 0
    /\ cells' = [cells EXCEPT ![w.n][0] = RetryHdr]
    \* The same bytes again: the page is dirty again, no longer a dropped one.
    /\ dropped' = dropped \ {<<w.n, 0, RetryHdr>>}
    /\ w' = [w EXCEPT !.pc = "hsync", !.nh = RetryHdr, !.mark = FALSE]
    /\ UNCHANGED <<dcells, nreg, dnreg, tabVars, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* RetryIdx: the change's header sync returned and its Index write or sync *)
(* failed: write and sync the Index again, no header write.  IdxSame: the  *)
(* attempt's Index record again, from memory, over whatever the page cache *)
(* holds at slot 1.                                                         *)
LastIdx == LET C == {id \in 1..(nextR - 1) : /\ rec[id].kind = "I" /\ rec[id].h = w.nh
                                            /\ rec[id].p = w.n /\ rec[id].k = 1} IN
           IF C = {} THEN 0 ELSE MaxOf(C)
IdxRetry ==
    /\ RetryIdx /\ w.pc = "idle" /\ NeedChange /\ w.hok
    /\ UNCHANGED <<tabVars, g>>
    /\ IF IdxSame /\ LastIdx # 0
       THEN /\ cells' = [cells EXCEPT ![w.n][1] = LastIdx]
            /\ dropped' = dropped \ {<<w.n, 1, LastIdx>>}
            /\ w' = [w EXCEPT !.pc = "isync", !.mark = FALSE]
            /\ UNCHANGED <<dcells, nreg, dnreg>>
            /\ Observe
       ELSE /\ w' = [w EXCEPT !.pc = "idx", !.mark = FALSE]
            /\ UNCHANGED <<fileVars, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* MutOpenReadBack: the writer open has synced (Reopen); it now reads the  *)
(* in-progress header back.  The same (seq and nonce): continue from the   *)
(* Index; otherwise from a new header.                                     *)
OpenReadBack ==
    /\ w.pc = "orb"
    /\ w' = IF cells[w.n][0] = w.nh THEN [w EXCEPT !.pc = "idx", !.hok = TRUE]
            ELSE [w EXCEPT !.pc = "idle", !.nh = 0]
    /\ UNCHANGED <<fileVars, tabVars, g, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

StartChange ==
    /\ w.pc = "idle" /\ NeedChange /\ nextH <= MaxHdr /\ RetryHdr = 0 /\ ~w.hok
    /\ \E p \in IF w.n # -1 THEN {w.n} ELSE NewPos :
       LET h == nextH
           hd == [p |-> p, seq |-> w.high + 1, role |-> "H", ps |-> hi[w.h].seq, pe |-> w.good,
                  fn |-> w.gnum + 1, hs |-> IF Tomb THEN w.high + 1 ELSE 0] IN
       /\ hi' = [hi EXCEPT ![h] = hd]
       /\ nextH' = h + 1
       \* A retry at the change's position may overwrite a header whose failed
       \* Index a later sync made durable: that region holds only that Index,
       \* whose catalog the retry's Index restates, so it is not counted.
       /\ g' = [g EXCEPT !.punchBad = g.punchBad \/ (p # w.n /\ NamedDurably(p))]
       /\ IF MutHdrAfterIndex
          THEN /\ nextR <= MaxRec
               /\ rec' = [rec EXCEPT ![nextR] = IdxRec(h, hd.seq, p, 1, hd.fn, hd.seq)]
               /\ nextR' = nextR + 1
               /\ cells' = [cells EXCEPT ![p][1] = nextR]
               /\ w' = [w EXCEPT !.pc = "hdr", !.n = p, !.nh = h, !.high = hd.seq, !.hhs = IF Tomb THEN hd.seq ELSE 1,
                                 !.use = w.use \cup {p}, !.mark = FALSE]
          ELSE /\ cells' = [cells EXCEPT ![p][0] = h]
               /\ w' = [w EXCEPT !.pc = "hsync", !.n = p, !.nh = h, !.high = hd.seq, !.hhs = IF Tomb THEN hd.seq ELSE 1,
                                 !.use = w.use \cup {p}, !.mark = FALSE]
               /\ UNCHANGED <<rec, nextR>>
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, synced>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

HdrWrite ==
    /\ w.pc = "hdr"
    /\ cells' = [cells EXCEPT ![w.n][0] = w.nh]
    /\ w' = [w EXCEPT !.pc = "hsync"]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, tabVars, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* The change completes (its Index sync returned): the new region is the  *)
(* base; the left region's tail after its prev_end is punched (§R6.3 step *)
(* 4); the hold on regions a failed commit named ends (§R7.2).  Only now: *)
(* until the Index is durable, a torn retry of the header makes the left  *)
(* region the newest head again, its failed commits back in its log.      *)
Switch ==
    LET old == w.p
        pe == hi[w.nh].pe
        cut(c) == [c EXCEPT ![old] = [s \in Slots |-> IF s >= pe THEN 0 ELSE c[old][s]]] IN
    /\ \/ /\ ~TailLate
          /\ cells' = cut(cells)
          /\ dcells' = IF PunchLazy THEN SyncedCells ELSE cut(SyncedCells)
       \/ /\ PunchFail /\ ~TailSure /\ ~TailLate   \* the tail punch fails (§R7.3: not an error)
          /\ cells' = cells /\ dcells' = SyncedCells
       \/ /\ TailLate                 \* the punch is queued: TailPunch issues it
          /\ cells' = cells /\ dcells' = SyncedCells
    /\ g' = [g EXCEPT !.unsure = {}]
    \* The new base's log is its Index: the parts it names are live (§R7.1).
    \* IdxHold: the hold moves to what the new Index names (§R6.3, §R7.2).
    /\ LET nm == IF cells[w.n][1] = 0 THEN {} ELSE rec[cells[w.n][1]].pt
           li == IF ~IdxHold \/ MutNoIdxHold \/ cells[w.n][1] = 0 THEN {}
                 ELSE RefRegs(rec[cells[w.n][1]]) IN
       w' = [w EXCEPT !.pc = "idle", !.p = w.n, !.h = w.nh, !.k = 2, !.good = 2,
                      !.num = hi[w.nh].fn, !.gnum = hi[w.nh].fn, !.ab = FALSE, !.n = -1, !.nh = 0, !.mark = FALSE,
                      !.held = {}, !.hok = FALSE, !.hp = {}, !.pt = nm, !.pq = 0, !.rq = 0, !.lp = nm,
                      !.li = li, !.hf = FALSE,
                      !.tq = IF TailLate THEN w.tq \cup {<<old, pe, w.h>>} ELSE w.tq]

(* TailLate: the left region's tail punch, queued by Switch, issued later  *)
(* (§R7.3: after §7's full sync that follows the change; the writer issues *)
(* it from that sync, which may come after more commits, reader steps, a   *)
(* close, or inside the change's own frees of held positions or of cold   *)
(* regions nothing keeps).  t is <<position, prev_end, left header>>; the  *)
(* punch needs the position to hold the left header still (it is not      *)
(* reused: Free drops the entry).  The model's syncs are all full syncs,   *)
(* so it may issue the punch at any idle state after Switch, as early as   *)
(* the step after it.  A writer stopped at the cap can still issue a       *)
(* queued punch from a full sync; the model's stopped writer ("down")      *)
(* takes no step.  PunchFail: it fails (the queue entry goes, as the       *)
(* writer's does after a failed punch or under ENOSPC).  TailBad: the      *)
(* punch removes a slot the durable log names, or the durable base's.     *)
TailBad(p, pe) == LET d == DurOpen IN
                  d.t = "opened" /\ \/ p = d.base
                                    \/ \E e \in d.cat \cup (IF IdxHold THEN IdxRefs(d.ids) ELSE {}) :
                                          e[3] = p /\ e[4] >= pe
TailPunch(t) ==
    LET p == t[1]
        pe == t[2]
        cut(c) == [c EXCEPT ![p] = [s \in Slots |-> IF s >= pe THEN 0 ELSE c[p][s]]] IN
    /\ TailLate /\ t \in w.tq /\ w.pc \in {"idle", "closed"}
    /\ cells[p][0] = t[3]
    /\ \/ /\ cells' = cut(cells)
          /\ dcells' = IF PunchLazy THEN dcells ELSE cut(dcells)
       \/ /\ PunchFail
          /\ UNCHANGED <<cells, dcells>>
    /\ w' = [w EXCEPT !.tq = w.tq \ {t}]
    /\ g' = [g EXCEPT !.punchBad = g.punchBad \/ TailBad(p, pe)]
    /\ UNCHANGED <<nreg, dnreg, dropped, tabVars>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

HSyncOK ==
    /\ w.pc = "hsync"
    /\ SyncRest
    /\ IF MutHdrAfterIndex
       THEN Switch
       ELSE /\ w' = [w EXCEPT !.pc = "idx", !.held = IF HoldToHeader THEN {} ELSE w.held,
                              !.hok = RetryIdx]
            /\ dcells' = SyncedCells
            /\ UNCHANGED <<cells, g>>
    /\ UNCHANGED <<nreg, rec, nextR, hi, nextH>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* A failed header or Index sync: retried at the same position (§R6.3).  *)
(* RetryIdx: after the header's sync returned (w.hok), the Index alone.   *)
(* RetryMove: after a failed header sync, the change leaves the position   *)
(* (still in use, held until a change completes) for another; CapN counts *)
(* it once, when it becomes held.                                         *)
(* With Parts, a failed Index sync holds its parts' regions (§R7.2), and  *)
(* a failed header sync sets w.hf: the retry goes from step 2, past the   *)
(* parts, so no part is written until the change completes (§R6.3).       *)
ChangeSyncBad ==
    /\ w.pc \in {"hsync", "isync"}
    /\ SyncBad
    /\ LET fi == IF w.pc = "isync" THEN cells[w.n][1] ELSE 0
           hd == IF fi = 0 THEN w.held ELSE HoldParts(rec[fi].pt) IN
       /\ w' = IF RetryMove /\ ~w.hok
               THEN [w EXCEPT !.pc = "idle", !.nh = 0, !.n = -1, !.held = hd \cup {w.n},
                              !.hp = w.hp \cup {w.n}, !.fl = IF w.n \in w.hp THEN w.fl ELSE Fl1,
                              !.hf = Parts]
               ELSE [w EXCEPT !.pc = "idle", !.nh = IF w.hok THEN w.nh ELSE 0, !.held = hd]
       /\ g' = IF fi = 0 THEN g ELSE [g EXCEPT !.fidx = FailIdx(fi)]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

IdxWrite ==
    /\ w.pc = "idx" /\ nextR <= MaxRec
    /\ LET id == nextR IN
       /\ rec' = [rec EXCEPT ![id] = IdxRec(w.nh, hi[w.nh].seq, w.n, 1, hi[w.nh].fn, w.high)]
       /\ nextR' = id + 1
       /\ cells' = [cells EXCEPT ![w.n][1] = id]
    /\ w' = [w EXCEPT !.pc = "isync"]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

ISyncOK ==
    /\ w.pc = "isync"
    /\ SyncRest
    /\ Switch
    /\ UNCHANGED <<nreg, rec, nextR, hi, nextH>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* §R6.3, last paragraph: a cold region's header is synced before any     *)
(* Blobs record is written into it.                                        *)
OpenCold ==
    /\ (Clean \/ Parts) /\ w.pc = "idle" /\ w.c = -1 /\ FreePos # {} /\ nextH <= MaxHdr
    /\ LET p == Min(FreePos)
           h == nextH IN
       /\ hi' = [hi EXCEPT ![h] = [p |-> p, seq |-> w.high + 1, role |-> "C", ps |-> 0,
                                   pe |-> 0, fn |-> 0, hs |-> IF Tomb THEN w.hhs ELSE 0]]
       /\ nextH' = h + 1
       /\ cells' = [cells EXCEPT ![p][0] = h]
       /\ g' = [g EXCEPT !.punchBad = g.punchBad \/ NamedDurably(p)]
       /\ w' = [w EXCEPT !.pc = "csync", !.c = p, !.ch = h, !.ck = 1, !.high = w.high + 1,
                         !.use = w.use \cup {p}]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, rec, nextR, synced>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

ColdSyncOK ==
    /\ w.pc \in {"csync", "bsync"}
    /\ SyncOK
    /\ w' = IF w.pc = "bsync"
            THEN [w EXCEPT !.pc = "idle", !.ck = w.ck + 1,
                           !.copy = w.copy \cup {<<rec[w.cur].x, hi[w.ch].seq, w.c, w.ck>>}]
            ELSE [w EXCEPT !.pc = "idle"]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, g, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* §R7.4: a failed Blobs write or sync stops the cleaning; the cold region *)
(* is closed and, naming nothing, later freed.                             *)
ColdSyncBad ==
    /\ w.pc \in {"csync", "bsync"}
    /\ SyncBad
    /\ w' = Unpend([w EXCEPT !.pc = "idle", !.c = -1, !.copy = {}])
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, g, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

CopyBlob(x) ==
    /\ Clean /\ w.pc = "idle" /\ w.c # -1 /\ w.ck <= K /\ nextR <= MaxRec
    /\ Has(w.cat, x) /\ LocOf(w.cat, x)[3] # w.c
    /\ ~\E cp \in w.copy : cp[1] = x
    /\ LET id == nextR IN
       /\ rec' = [rec EXCEPT ![id] = NewRec(w.ch, w.c, w.ck, 0, "B", x, NoLoc, {}, 0)]
       /\ nextR' = id + 1
       /\ cells' = [cells EXCEPT ![w.c][w.ck] = id]
       /\ w' = [w EXCEPT !.pc = "bsync", !.cur = id]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* §R7.2 and §R7.3: free a region in use that is not the base, the change *)
(* in progress or the open cold region and that the catalog of            *)
(* acknowledged commits does not name; punch it whole (PunchFail: the     *)
(* punch may fail, leaving it as it was).  MutEarlyFree counts a commit    *)
(* whose sync has not returned.  Tomb: write a tombstone over the header  *)
(* slot, with the next seq and head_seq; TombSync syncs and then punches   *)
(* the rest (a batch of one: each free has its own sync).  The region is  *)
(* free to the writer from the tombstone's write.                          *)
FreeCat == IF MutEarlyFree /\ w.pc = "sync" THEN Apply(w.cat, w.cur) ELSE w.cat
Rest(c, p) == [c EXCEPT ![p] = [s \in Slots |-> IF s = 0 THEN c[p][0] ELSE 0]]
Free(p) ==
    /\ w.pc \in (IF Tomb THEN {"idle"} ELSE {"idle", "sync"})
    /\ p \in w.use /\ p \notin {w.p, w.n, w.c}
    /\ ~\E e \in FreeCat : e[3] = p
    /\ p \notin PartRegs(w.lp) \cup w.li
    /\ FixFailedHold => p \notin (IF MutFreeHeld THEN w.held \ w.hp ELSE w.held)
    /\ g' = [g EXCEPT !.punchBad = g.punchBad \/ NamedDurably(p)]
    /\ IF ~Tomb
       THEN /\ w' = [w EXCEPT !.use = w.use \ {p}, !.tq = {u \in w.tq : u[1] # p}]
            /\ \/ /\ cells' = [cells EXCEPT ![p] = [s \in Slots |-> 0]]
                  /\ dcells' = IF PunchLazy THEN dcells ELSE [dcells EXCEPT ![p] = [s \in Slots |-> 0]]
               \/ PunchFail /\ UNCHANGED <<cells, dcells>>
            /\ UNCHANGED <<hi, nextH>>
       ELSE LET t == nextH
                c1 == [cells EXCEPT ![p][0] = t] IN
            /\ t <= MaxHdr
            /\ hi' = [hi EXCEPT ![t] = [p |-> p, seq |-> w.high + 1, role |-> "T", ps |-> 0,
                                       pe |-> 0, fn |-> 0, hs |-> IF Tomb THEN w.hhs ELSE 0]]
            /\ nextH' = t + 1
            /\ w' = [w EXCEPT !.use = w.use \ {p}, !.pc = "tsync", !.tp = p,
                              !.tq = {u \in w.tq : u[1] # p},
                              !.high = IF MutSeqNoTomb THEN w.high ELSE w.high + 1]
            /\ IF MutPunchFirst
               THEN \/ /\ cells' = Rest(c1, p)
                       /\ dcells' = IF PunchLazy THEN dcells ELSE Rest(dcells, p)
                    \/ PunchFail /\ cells' = c1 /\ UNCHANGED dcells
               ELSE cells' = c1 /\ UNCHANGED dcells
    /\ UNCHANGED <<nreg, dnreg, dropped, rec, nextR, synced>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* Tomb: the tombstone's sync; if it returns, the rest is punched (unless  *)
(* MutPunchFirst did it already; PunchFail, PunchLazy as for any punch).   *)
(* If it fails, the region stays unpunched (§R7.3).                        *)
TombSync ==
    /\ w.pc = "tsync"
    /\ LET p == w.tp IN
       \/ /\ SyncRest
          /\ \/ /\ ~MutPunchFirst
                /\ cells' = Rest(cells, p)
                /\ dcells' = IF PunchLazy THEN SyncedCells ELSE Rest(SyncedCells, p)
             \/ /\ MutPunchFirst \/ PunchFail
                /\ UNCHANGED cells
                /\ dcells' = SyncedCells
       \/ /\ SyncBad
          /\ UNCHANGED cells
    /\ w' = [w EXCEPT !.pc = "idle", !.tp = -1]
    /\ UNCHANGED <<nreg, rec, nextR, hi, nextH, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* §R6.5: a clean close writes an Index and Closed and syncs. *)
Close ==
    /\ Closes /\ w.pc = "idle" /\ ~NeedChange /\ w.n = -1 /\ ~(Markers /\ w.mark)
    /\ w.k + 1 <= K /\ nextR + 1 <= MaxRec
    /\ LET i == nextR
           x == nextR + 1 IN
       /\ rec' = [rec EXCEPT ![i] = IdxRec(w.h, hi[w.h].seq, w.p, w.k, w.num + 1, w.high),
                             ![x] = NewRec(w.h, w.p, w.k + 1, w.num + 2, "X", 0, NoLoc, {}, 0)]
       /\ nextR' = nextR + 2
       /\ cells' = [cells EXCEPT ![w.p][w.k] = i, ![w.p][w.k + 1] = x]
       /\ w' = [w EXCEPT !.pc = "xsync"]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

CloseSync ==
    /\ w.pc = "xsync"
    /\ LET i == cells[w.p][w.k]
           nm == rec[i].pt IN
       \/ /\ SyncOK
          /\ w' = [w EXCEPT !.pc = "closed", !.k = w.k + 2, !.good = w.k + 2, !.num = w.num + 2,
                            !.gnum = w.num + 2, !.pt = nm, !.pq = 0, !.rq = 0,
                            !.lp = IF MutPartNewest THEN nm ELSE w.lp \cup nm, !.li = LiAdd(rec[i])]
          /\ UNCHANGED g
       \/ /\ SyncBad
          /\ w' = [w EXCEPT !.pc = "idle", !.k = w.k + 2, !.ab = TRUE, !.fl = Fl1, !.pt = nm,
                            !.held = IF MutNoCloseHold THEN w.held ELSE HoldParts(nm)]
          /\ g' = [g EXCEPT !.fidx = FailIdx(i)]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* Parts (§R3.1, §R7.4).  PartWrite(0) writes a part holding the entries  *)
(* no part holds (§R3.1's "Moving entries"); PartWrite(q) writes a part    *)
(* holding the live entries of part q, which it replaces in the next       *)
(* Index (§R7.4 step 5's rewrite, and §R3.1's rule, whose live entries     *)
(* return inline and move to a new part in the same Index).  Each goes in  *)
(* the open cold region and is synced before any Index names it; at a     *)
(* region change, before the new header (StartChange needs w.n = -1), and *)
(* not after a failed header write or sync of the change (w.hf: §R6.3     *)
(* sends that retry to step 2).  A writer open that completes a change    *)
(* in progress may write parts first (§R12).                               *)
(* MutPartNoSync: no sync of its own; with a change, it is written after   *)
(* the header's sync, before the Index.                                    *)
PartWrite(q) ==
    LET body == IF q = 0 THEN w.cat \ InPart ELSE rec[q].cat \cap w.cat
        id == nextR IN
    /\ Parts /\ w.pq = 0 /\ w.c # -1 /\ w.ck <= K /\ nextR <= MaxRec
    /\ \/ w.pc = "idle" /\ w.n = -1 /\ (~w.hf \/ MutNoHfGuard)
       \/ MutPartNoSync /\ w.pc = "idx"
    /\ (q # 0 => rec[q].p # w.c)
    /\ body # {}
    /\ rec' = [rec EXCEPT ![id] = NewRec(w.ch, w.c, w.ck, 0, "P", q, NoLoc, body, 0)]
    /\ nextR' = id + 1
    /\ cells' = [cells EXCEPT ![w.c][w.ck] = id]
    /\ w' = IF MutPartNoSync
            THEN [w EXCEPT !.ck = w.ck + 1, !.pt = (w.pt \ {q}) \cup {id}, !.pq = id, !.rq = q]
            ELSE [w EXCEPT !.pc = "psync", !.cur = id, !.rq = q]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* The part's sync.  A failure closes the open cold region and the part   *)
(* is never named (§R7.4, last paragraph but one).                          *)
PartSync ==
    /\ w.pc = "psync"
    /\ \/ /\ SyncOK
          /\ w' = [w EXCEPT !.pc = "idle", !.ck = w.ck + 1, !.pt = (w.pt \ {w.rq}) \cup {w.cur},
                            !.pq = w.cur]
       \/ /\ SyncBad
          /\ w' = [w EXCEPT !.pc = "idle", !.c = -1, !.copy = {}, !.rq = 0]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, g, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* The writer closes its open cold region (it is full, in a file; the     *)
(* model's policy is free); copies not yet named by a MoveBlobs are given  *)
(* up, and a pending part is not named.                                    *)
CloseCold ==
    /\ Parts /\ w.pc = "idle" /\ w.c # -1 /\ w.ck > 1
    /\ w' = Unpend([w EXCEPT !.c = -1, !.copy = {}])
    /\ UNCHANGED <<fileVars, tabVars, g, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* An Index in the head region's log (a cleaning's, §R7.4 step 1, or the  *)
(* cadence's, §R4), when the writer has parts to name.  Its sync returns: *)
(* the parts it names join the live set (MutPartNewest: replace it).  It  *)
(* fails: the writer leaves the region (§R6.4), and the parts' regions are *)
(* held (§R7.2).                                                           *)
LogIndex ==
    /\ Parts /\ w.pc = "idle" /\ ~NeedChange /\ w.n = -1 /\ ~(Markers /\ w.mark)
    /\ nextR <= MaxRec /\ w.pt # {}
    /\ LET id == nextR IN
       /\ rec' = [rec EXCEPT ![id] = IdxRec(w.h, hi[w.h].seq, w.p, w.k, w.num + 1, w.high)]
       /\ nextR' = id + 1
       /\ cells' = [cells EXCEPT ![w.p][w.k] = id]
       /\ w' = [w EXCEPT !.pc = "lsync", !.cur = id]
    /\ UNCHANGED <<dcells, nreg, dnreg, dropped, hi, nextH, synced, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

LogSync ==
    /\ w.pc = "lsync"
    /\ LET nm == rec[w.cur].pt IN
       \/ /\ SyncOK
          /\ w' = [w EXCEPT !.pc = "idle", !.k = w.k + 1, !.good = w.k + 1, !.num = w.num + 1,
                            !.gnum = w.num + 1, !.mark = FALSE, !.pt = nm, !.pq = 0, !.rq = 0,
                            !.lp = IF MutPartNewest THEN nm ELSE w.lp \cup nm,
                            !.li = IF MutNoLogHold THEN w.li ELSE LiAdd(rec[w.cur])]
          /\ UNCHANGED g
       \/ /\ SyncBad
          /\ w' = [w EXCEPT !.pc = "idle", !.k = w.k + 1, !.ab = TRUE, !.fl = Fl1, !.pt = nm,
                            !.held = HoldParts(nm)]
          /\ g' = [g EXCEPT !.fidx = FailIdx(w.cur)]
    /\ UNCHANGED <<cells, nreg, rec, nextR, hi, nextH, rseen, rchg, rmv>>
    /\ UnchRd
    /\ HWNext

(* The items of a commit whose sync had not returned: it may survive or not. *)
InFlight == IF w.pc = "sync" THEN Touch(w.cur) ELSE {}

(* A kill of the writer: the page cache keeps every write. *)
Kill ==
    /\ Live /\ g.crashes < MaxCrash
    /\ w' = [w EXCEPT !.pc = "down"]
    /\ g' = [g EXCEPT !.crashes = g.crashes + 1, !.unsure = g.unsure \cup InFlight]
    /\ UNCHANGED <<fileVars, tabVars, rVars>>
    /\ HWNext

(* A power loss: each slot written since the last sync keeps its new value *)
(* or its old one; a header slot may also be torn (does not check); an     *)
(* unsynced growth survives or not.  Every process dies, readers included. *)
Power ==
    /\ PowerLoss /\ w.pc # "refused" /\ g.crashes < MaxCrash
    /\ \E keep \in SUBSET Dirty, torn \in SUBSET {d \in Dirty : d[2] = 0},
          nl \in {nreg, dnreg} :
         LET c2 == [p \in Pos |-> [s \in Slots |->
                      IF p >= nl THEN 0
                      ELSE IF <<p, s>> \in torn THEN 0
                      ELSE IF <<p, s>> \in keep THEN cells[p][s] ELSE dcells[p][s]]]
         IN /\ cells' = c2 /\ dcells' = c2 /\ nreg' = nl /\ dnreg' = nl
    /\ dropped' = {}
    /\ w' = [w EXCEPT !.pc = "down"]
    /\ g' = [g EXCEPT !.crashes = g.crashes + 1, !.unsure = g.unsure \cup InFlight]
    /\ rd' = [r \in Readers |-> NoA]
    /\ view' = [r \in Readers |-> NoView]
    /\ rseen' = [r \in Readers |-> {}]
    /\ rchg' = [r \in Readers |-> FALSE]
    /\ rmv' = [r \in Readers |-> {}]
    /\ UNCHANGED <<tabVars, rres, rbad, rbq, rops>>
    /\ HWNext

(* A dropped page leaves the cache: reads see the durable bytes. *)
Evict(d) ==
    /\ d \in dropped /\ cells[d[1]][d[2]] = d[3]
    /\ cells' = [cells EXCEPT ![d[1]][d[2]] = dcells[d[1]][d[2]]]
    /\ dropped' = dropped \ {d}
    /\ UNCHANGED <<dcells, nreg, dnreg, tabVars, w, g>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

(* What a writer open that found a change in progress cannot settle: the  *)
(* records after prev_end in the base, which a power loss before the      *)
(* change's header is durable can bring back (a failed commit becoming    *)
(* durable, §R8.2).                                                        *)
Pending(s) ==
    IF s.ip = -1 THEN {}
    ELSE UNION {Touch(cells[s.base][k]) :
                  k \in {k \in RecSlots : k >= s.end /\ RecOK(cells, s.base, k, s.bh)}}

(* §R6.4, writer open: §R5 under the lock; write again and sync the base's *)
(* log (the in-progress change's base up to prev_end); continue after      *)
(* Closed, otherwise change region (at the in-progress position if any);  *)
(* punch every region with a header that checks that is not named, the    *)
(* base or the change in progress.                                         *)
Reopen ==
    /\ w.pc \in {"down", "closed"} /\ g.opens < MaxOpens
    /\ LET s == StaticOpen(cells, nreg) IN
       IF s.t # "opened"
       THEN /\ w' = [w EXCEPT !.pc = "refused"]
            /\ g' = [g EXCEPT !.refused = TRUE, !.opens = g.opens + 1]
            /\ UNCHANGED <<fileVars, synced>>
       ELSE LET b == s.base
                rew == {<<b, k>> : k \in 1..(s.end - 1)}
                d1 == [p \in Pos |-> [k \in Slots |->
                         IF Dropped(p, k) /\ <<p, k>> \notin rew THEN dcells[p][k]
                         ELSE cells[p][k]]]
                \* Parts: every part an Index in the base's log names is live
                \* (§R6.4, §R7.1); MutOpenKeepNoParts leaves them out.
                lpo == IF MutOpenKeepNoParts THEN {} ELSE PartsOf(s.ids)
                lastI == s.ids[MaxOf({i \in 1..Len(s.ids) : rec[s.ids[i]].kind = "I"})]
                \* With Parts, the writer open keeps every region an Index in the
                \* base's log names an entry in, inline items too (§R6.4, §R7.2's
                \* Index hold).  MutOpenNoIdxHold: its parts' entries only.
                li == IF ~Parts THEN {}
                      ELSE IF MutOpenNoIdxHold
                      THEN {e[3] : e \in UNION {IF rec[s.ids[i]].kind = "I"
                                                THEN TIdxCat(Tb, rec[s.ids[i]]) \ rec[s.ids[i]].cat
                                                ELSE {} : i \in 1..Len(s.ids)}}
                      ELSE {e[3] : e \in IdxRefs(s.ids)}
                keep == {e[3] : e \in s.cat} \cup {b} \cup (IF s.ip # -1 THEN {s.ip} ELSE {})
                        \cup PartRegs(lpo) \cup li
                punch == {p \in 0..(nreg - 1) : p \notin keep /\ cells[p][0] # 0
                                                /\ HRole(cells[p][0]) # "T"}
                \* With a change in progress, the punches wait until it completes
                \* (§R6.4 "It then ..."): a record past prev_end in the base can be
                \* the log again if the retried header is torn.  They are held, and
                \* Free takes them after Switch.
                late == s.ip # -1 /\ ~OpenPunchEarly
                \* Tomb: the open frees them by tombstone, as Free does, after it.
                now == IF late \/ Tomb THEN {} ELSE punch
                last == rec[s.ids[Len(s.ids)]]
                cont == s.ip = -1 /\ last.kind = "X" IN
            /\ \E P \in SUBSET now :
                 /\ (~PunchFail => P = now)
                 /\ cells' = [p \in Pos |-> IF p \in P THEN [k \in Slots |-> 0] ELSE cells[p]]
                 /\ dcells' = [p \in Pos |-> IF p \in P /\ ~PunchLazy THEN [k \in Slots |-> 0]
                                            ELSE d1[p]]
            /\ dnreg' = nreg
            /\ dropped' = {d \in dropped : <<d[1], d[2]>> \notin rew /\ cells[d[1]][d[2]] = d[3]}
            /\ synced' = synced \cup ({d1[p][k] : p \in Pos, k \in RecSlots} \ {0})
            \* RetryIdx: the change in progress is completed elsewhere; its position
            \* is held.  MutOpenReadBack: Reopen's step is the sync; the read-back
            \* follows (OpenReadBack).
            /\ LET orb == RetryIdx /\ MutOpenReadBack /\ s.ip # -1
                   mv == RetryIdx /\ ~MutOpenReadBack /\ s.ip # -1 IN
               w' = [pc |-> IF orb THEN "orb" ELSE "idle",
                     op |-> "-", cur |-> 0, p |-> b, h |-> s.bh, k |-> s.end,
                     good |-> s.end, num |-> last.num, gnum |-> last.num, ab |-> ~cont, cat |-> s.cat,
                     use |-> keep \cup (IF (late \/ Tomb) /\ ~MutOpenUnnamed THEN punch ELSE {}),
                     n |-> IF mv THEN -1 ELSE s.ip,
                     nh |-> IF orb THEN cells[s.ip][0] ELSE 0, c |-> -1, ch |-> 0, ck |-> 0,
                     copy |-> {}, high |-> HighSeq(cells, nreg, s.ids), mark |-> FALSE,
                     held |-> (IF late /\ ~MutOpenUnnamed THEN punch ELSE {})
                              \cup (IF mv THEN {s.ip} ELSE {}),
                     hhs |-> IF Tomb THEN HighHead(cells, nreg) ELSE 1, tp |-> -1,
                     hok |-> FALSE, hp |-> IF mv THEN {s.ip} ELSE {}, fl |-> 0,
                     pt |-> rec[lastI].pt, pq |-> 0, rq |-> 0, lp |-> lpo, li |-> li, hf |-> FALSE,
                     tq |-> {}]
            /\ g' = [g EXCEPT !.durBad = g.durBad \/ ~DurOK(s.cat), !.expect = s.cat,
                              !.unsure = Pending(s), !.opens = g.opens + 1,
                              !.adopted = g.adopted \/ \E i \in 1..Len(s.ids) : s.ids[i] \in g.fidx,
                              !.okp = g.okp \/ lpo # {},
                              \* IdxHold, for the witnesses: the in-progress header the
                              \* open found, and the seq the open's writer starts from.
                              !.oh = IF IdxHold /\ s.ip # -1 THEN cells[s.ip][0] ELSE 0,
                              !.oseq = IF IdxHold THEN HighSeq(cells, nreg, s.ids) ELSE 0,
                              \* and whether every record of the log it read was durable.
                              !.odur = IdxHold /\ \A i \in 1..Len(s.ids) : s.ids[i] \in synced]
    /\ UNCHANGED <<nreg, rec, nextR, hi, nextH>>
    /\ UnchRd
    /\ Observe
    /\ HWNext

-----------------------------------------------------------------------------
(* Readers. *)

(* What a read of position p's header slot can return: what it holds, or *)
(* (MixedRead) during a write of that block, a mix of the two (-h).  The   *)
(* model takes the write as done in its step and in progress until the     *)
(* writer's next step: a read in that window may return the mix, and an    *)
(* operation that starts in it may present the log as it was before the   *)
(* write (PreSeen).  Four reads take a mix: the open's vector (step 2) and *)
(* its step 6, the probe, and the in-progress header's re-read.  Every     *)
(* other header read (§R5 step 4's re-read, §R8.2 step 1, §R8.3) is atomic *)
(* and returns the new value.  That gives a mix's answer only where the    *)
(* reader holds a value other than the one being written.  Where it holds  *)
(* the new value already, a mix would differ from it and the new value     *)
(* does not, so the mix is not explored: §R5 step 4 and §R8.2 step 1 would *)
(* restart or open again (conservative), and §R8.3 would return Evicted    *)
(* (a needless Evicted, which BlobQuiet would report).                     *)
Rd(p) == {cells[p][0]} \cup (IF hw # <<>> /\ hw[1] = p THEN {-hw[2]} ELSE {})
PreSeen == IF hw = <<>> THEN {}
           ELSE Entries(StaticOpen([cells EXCEPT ![hw[1]][0] = hw[3]], nreg))

(* An idle reader keeps the kind of its last operation, for the invariants. *)
Idle(a) == [NoA EXCEPT !.op = a.op]

RUnch == UNCHANGED <<fileVars, tabVars, w, g, hw>>
Upd(f, r, v) == [f EXCEPT ![r] = v]
VecOf(a) == <<a.L, a.vec>>

(* A view is sound: it is the file's log (a plain view) or a prefix of it  *)
(* whose commits are synced (a synced view) at some instant of the        *)
(* operation (ViewsSound).                                                 *)
CheckView(r, cat, ids) ==
    rbad[r]
    \cup (IF r \in Pub
          THEN IF \E t \in rseen[r] : t[1] = cat /\ (t[2] = 0 \/ t[2] \in synced)
               THEN {} ELSE {"unsynced"}
          ELSE IF \E t \in rseen[r] : t[1] = cat /\ t[3] THEN {} ELSE {"notlinear"})
    \cup (IF \E i \in 1..Len(ids) : ids[i] \in rd[r].ex THEN {"excluded"} ELSE {})

(* Commits a later head region's durable header excludes: past its        *)
(* prev_end in the region it names (§R8.2 step 4).  (A header whose sync   *)
(* failed can vanish with its dropped page; it excluded nothing.)          *)
Excluded == {cells[d[1]][d[2]] : d \in {d \in Pos \X RecSlots :
                 /\ HRole(cells[d[1]][0]) = "H"
                 /\ cells[d[1]][d[2]] # 0 /\ rec[cells[d[1]][d[2]]].kind \in Ops
                 /\ \E q \in 0..(nreg - 1) : /\ HRole(cells[q][0]) = "H"
                                           /\ dcells[q][0] = cells[q][0]
                                           /\ hi[cells[q][0]].ps = HS(cells[d[1]][0])
                                           /\ d[2] >= hi[cells[q][0]].pe}} \ {0}

(* Head headers visible and durable now (synced, so not a dropped page),   *)
(* each with its Index checking or the newest head.  Left out: a durable   *)
(* change header whose Index does not check and that a later head          *)
(* outranks.  Usually a later head with the same prev_* superseded it      *)
(* (RetryIdx's writer open, RetryMove), so its log is the base to the      *)
(* prev_end the later head names; a later free can tombstone that head and *)
(* leave it with no such head, but its seq is then below a completed head  *)
(* that checks, which stays in this set.                                   *)
DurHeads == {cells[q][0] : q \in {q \in 0..(nreg - 1) :
                 /\ HRole(cells[q][0]) = "H" /\ dcells[q][0] = cells[q][0]
                 /\ \/ IndexOK(cells, q, cells[q][0])
                    \/ \A p \in Heads(cells, nreg) : HS(cells[p][0]) <= HS(cells[q][0])}}

(* The view's in-progress change has completed: its Index checks and is   *)
(* durable.                                                                 *)
IPDone(v) == v.ip # -1 /\ IndexOK(cells, v.ip, v.ih) /\ dcells[v.ip][1] = cells[v.ip][1]
                      /\ dcells[v.ip][0] = v.ih

(* Round 5's weaker claim (§R8.2): a refresh never presents a view older  *)
(* than a head whose header was synced before it began: a durable head    *)
(* other than the view's base and its in-progress header, with a seq above *)
(* the base's, or the in-progress header itself once its change has        *)
(* completed (durably) before the refresh began ("behind").                *)
Behind(r, v) == IF /\ Probe5
                   /\ \/ \E x \in rd[r].dh : x \notin {v.bh, v.ih} /\ HS(x) > HS(v.bh)
                      \/ rd[r].ipd
                THEN {"behind"} ELSE {}

Finish(r, res) ==
    /\ rres' = Upd(rres, r, res)
    /\ rd' = Upd(rd, r, Idle(rd[r]))
    /\ UNCHANGED <<view, rbad, rbq, rops, rseen, rchg, rmv>>

NewAttempt(a, rs, pv, pe) ==
    [NoA EXCEPT !.pc = "o_len", !.op = a.op, !.x = a.x, !.restarts = rs, !.pvec = pv, !.perr = pe,
                !.ex = a.ex, !.dh = a.dh, !.ipd = a.ipd]
Reopen0(a) == NewAttempt(a, 0, <<0, [p \in Pos |-> 0]>>, NoErr)

Restart(r, a, key) ==
    IF a.restarts + 1 > RESTARTS THEN Finish(r, "evicted")
    ELSE /\ rd' = Upd(rd, r, NewAttempt(a, a.restarts + 1, VecOf(a), key))
         /\ UNCHANGED <<view, rres, rbad, rbq, rops, rseen, rchg, rmv>>

Goto(r, a) == /\ rd' = Upd(rd, r, a)
              /\ UNCHANGED <<view, rres, rbad, rbq, rops, rseen, rchg, rmv>>

(* An open's error.  As drafted, §R5 steps 3 and 4 report Corrupt at once; *)
(* a step 5 mismatch restarts unless the attempt before read the same     *)
(* vector and met the same mismatch.  FixErrReread reads the headers again *)
(* first and restarts if they moved; if they did not, it still reports the *)
(* error only when the attempt before read the same vector and met the     *)
(* same error: a free region's header (zeros) can come back, free, used    *)
(* and freed again within one attempt.                                     *)
Err(r, a, key) ==
    IF FixErrReread
    THEN Goto(r, [a EXCEPT !.pc = "o_s6len", !.err = key])
    ELSE IF key[1] = "mismatch"
         THEN IF a.pvec = VecOf(a) /\ a.perr = key THEN Finish(r, "corrupt")
              ELSE Restart(r, a, key)
         ELSE Finish(r, "corrupt")

(* HSBound: the highest head_seq in the open's vector, if above the view's *)
(* h, and a position that holds it.                                        *)
VHS(a, p) == IF a.vec[p] <= 0 THEN 0 ELSE hi[a.vec[p]].hs
OpenH(a) == IF a.ip # -1 THEN HS(a.vec[a.ip]) ELSE HS(a.bh)
HBound(a) == LET m == MaxOf({VHS(a, p) : p \in 0..(a.L - 1)}) IN IF m > OpenH(a) THEN m ELSE 0
HBPos(a) == Min({p \in 0..(a.L - 1) : VHS(a, p) = HBound(a)})

(* The view an open leaves.  A synced view leaves out a final commit with *)
(* operations that nothing follows (§R2.5); records up to an in-progress  *)
(* change's prev_end are synced by its second rule.                        *)
(* Parts: a view whose catalog differs from the one the writer meant (a   *)
(* part's entry dropped or moved, brought back) is marked (NoRevived).     *)
Revived(cat, gcat) == IF Parts /\ cat # gcat THEN {"revived"} ELSE {}

OpenDone(r, a) ==
    LET ids == IF r \in Pub /\ a.ip = -1 /\ Len(a.ids) > 1
                  /\ rec[a.ids[Len(a.ids)]].kind \in Ops
               THEN SubSeq(a.ids, 1, Len(a.ids) - 1) ELSE a.ids
        last == ids[Len(ids)]
        cat == CatOf(ids)
        gcat == IF Parts THEN GCatOf(ids) ELSE {} IN
    /\ view' = Upd(view, r, [ok |-> TRUE, base |-> a.base, bh |-> a.bh, k |-> rec[last].k + 1,
                             lastId |-> last, cat |-> cat, vec |-> a.vec,
                             hh |-> IF ~Probe5 THEN 0 ELSE IF a.ip # -1 THEN HS(a.vec[a.ip]) ELSE HS(a.bh),
                             ip |-> IF Probe5 THEN a.ip ELSE -1,
                             ih |-> IF Probe5 /\ a.ip # -1 THEN a.vec[a.ip] ELSE 0,
                             hb |-> IF HSBound THEN HBound(a) ELSE 0,
                             hbp |-> IF HSBound /\ HBound(a) > 0 THEN HBPos(a) ELSE -1,
                             hbv |-> IF HSBound /\ HBound(a) > 0 THEN a.vec[HBPos(a)] ELSE 0,
                             pts |-> PartsOf(a.ids), gcat |-> gcat])
    /\ rres' = Upd(rres, r, "ok")
    /\ rbad' = Upd(rbad, r, CheckView(r, cat, ids) \cup Revived(cat, gcat))
    /\ rd' = Upd(rd, r, Idle(a))
    /\ UNCHANGED <<rbq, rops, rseen, rchg, rmv>>

StartOp(r) ==
    /\ rd[r].pc = "idle"
    /\ \/ /\ ~view[r].ok /\ rres[r] = "-"
          /\ rd' = Upd(rd, r, [NoA EXCEPT !.pc = "o_len", !.op = "open", !.ex = Excluded])
          /\ UNCHANGED rops
       \/ /\ rres[r] # "-" /\ rops[r] > 0
          /\ rops' = Upd(rops, r, rops[r] - 1)
          /\ \/ rd' = Upd(rd, r, [NoA EXCEPT !.pc = "o_len", !.op = "open", !.ex = Excluded])
             \/ view[r].ok /\ rd' = Upd(rd, r, [NoA EXCEPT !.pc = "f_hdr", !.op = "refresh",
                                                         !.ex = Excluded,
                                                         !.dh = IF Probe5 THEN DurHeads ELSE {},
                                                         !.ipd = Probe5 /\ IPDone(view[r])])
             \/ view[r].ok /\ \E x \in Items(view[r].cat) :
                  rd' = Upd(rd, r, [NoA EXCEPT !.pc = "b_blob", !.op = "read", !.x = x])
    /\ rseen' = Upd(rseen, r, SeenNow \cup PreSeen)
    \* An operation that starts while a header write is in progress does not
    \* run on a file nothing changes (QuietOpen).
    /\ rchg' = Upd(rchg, r, hw # <<>>)
    /\ UNCHANGED <<view, rres, rbad, rbq, rmv>>
    /\ RUnch

(* §R5 step 2: the length, then each header. *)
OLen(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_len"
    /\ rd' = Upd(rd, r, [a EXCEPT !.pc = "o_hdr", !.L = nreg, !.i = 0, !.vec = [p \in Pos |-> 0]])
    /\ rmv' = Upd(rmv, r, {})
    /\ UNCHANGED <<view, rres, rbad, rbq, rops, rseen, rchg>>
    /\ RUnch

OHdr(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_hdr"
    /\ \E x \in Rd(a.i) :
         Goto(r, [a EXCEPT !.vec[a.i] = x, !.i = a.i + 1,
                           !.pc = IF a.i + 1 = a.L THEN "o_pick" ELSE "o_hdr"])
    /\ RUnch

VHeads(a) == {p \in 0..(a.L - 1) : HRole(a.vec[p]) = "H"}

(* Step 3: the head with the highest seq; its Index. *)
OPick(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_pick"
    /\ IF VHeads(a) = {} THEN Err(r, a, <<"nohead", 0>>)
       ELSE LET n == CHOOSE p \in VHeads(a) : \A q \in VHeads(a) : HS(a.vec[q]) <= HS(a.vec[p])
                h == a.vec[n] IN
            IF IndexOK(cells, n, h)
            THEN Goto(r, [a EXCEPT !.pc = "o_log", !.n = n, !.base = n, !.bh = h, !.lim = K,
                                   !.k = 2, !.ids = <<cells[n][1]>>, !.ip = -1])
            ELSE Goto(r, [a EXCEPT !.pc = "o_srch", !.n = n])
    /\ RUnch

(* Step 3, the search of a head whose Index does not check (one read of  *)
(* the rest of the region), then the base its prev_seq names.             *)
OSrch(r) ==
    LET a == rd[r]
        h == a.vec[a.n]
        Q == {q \in 0..(a.L - 1) : HRole(a.vec[q]) = "H" /\ HS(a.vec[q]) = hi[h].ps} IN
    /\ a.pc = "o_srch"
    /\ IF \E k \in 2..K : RecOK(cells, a.n, k, h)
       THEN Goto(r, [a EXCEPT !.pc = "o_reidx"])
       ELSE IF Q = {} THEN Err(r, a, <<"noprev", a.n>>)
       ELSE LET q == Min(Q) IN
            IF IndexOK(cells, q, a.vec[q])
            THEN Goto(r, [a EXCEPT !.pc = "o_log", !.base = q, !.bh = a.vec[q],
                                   !.lim = hi[h].pe - 1, !.k = 2, !.ids = <<cells[q][1]>>,
                                   !.ip = a.n])
            ELSE Err(r, a, <<"previdx", q>>)
    /\ RUnch

OReIdx(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_reidx"
    /\ IF IndexOK(cells, a.n, a.vec[a.n]) THEN Restart(r, a, NoErr)
       ELSE Err(r, a, <<"search", a.n>>)
    /\ RUnch

(* Step 4: the log, one record (or a lost marker and a record) a step. *)
OLog(r) ==
    LET a == rd[r]
        s == Fwd(cells, a.base, a.bh, a.k, a.lim, a.ids[Len(a.ids)]) IN
    /\ a.pc = "o_log"
    /\ IF s.t = "rec"
       THEN Goto(r, [a EXCEPT !.k = s.next, !.ids = Append(a.ids, s.id)])
       ELSE IF a.ip # -1 /\ a.k # a.lim + 1
            THEN Err(r, a, <<"gap", a.base>>)
            ELSE Goto(r, [a EXCEPT !.pc = "o_meta", !.pts = PartsOf(a.ids),
                                   !.todo = CatOf(a.ids) \cup (IF IdxHold THEN IdxRefs(a.ids) ELSE {})])
    /\ RUnch

(* A record checks at the slot after k in a head region (a failed commit,  *)
(* after which the writer writes nothing, has none).                       *)
Follows(p, k, h) == k < K /\ RecOK(cells, p, k + 1, h)

(* Steps 4 and 5, an item a step: its region's header in the vector holds *)
(* its seq (else a mismatch); a record in a head region checks, else that  *)
(* region's header is read again.  The items are the final catalog's and,  *)
(* with IdxHold, every reference of every Index in the log (§R5 step 4).  *)
(* Parts (§R5 steps 4 and 5): first the parts every Index in the log      *)
(* names, a part a step.  The model reads them after the log: a part never *)
(* changes, so when it is read decides only whether it is still there.    *)
(* Its region's header in the vector must hold its seq as a cold region    *)
(* (else a mismatch); a part whose slot does not hold it has its region's  *)
(* header read again: changed, restart; not, the attempt fails at step 4.  *)
OMeta(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_meta"
    /\ IF a.pts # {}
       THEN LET pid == CHOOSE x \in a.pts : TRUE
                q == rec[pid] IN
            IF q.p >= a.L \/ HS(a.vec[q.p]) # q.seq \/ HRole(a.vec[q.p]) # "C"
            THEN Err(r, a, <<"mismatch", pid>>)
            ELSE IF cells[q.p][q.k] = pid THEN Goto(r, [a EXCEPT !.pts = a.pts \ {pid}])
            ELSE IF MutNoMetaReread THEN Finish(r, "corrupt")
            ELSE IF cells[q.p][0] # a.vec[q.p] THEN Restart(r, a, NoErr)
            ELSE Err(r, a, <<"part", pid>>)
       ELSE IF a.todo = {}
       THEN IF MutNoMetaReread \/ MutNoStep6 THEN OpenDone(r, a)
            ELSE Goto(r, [a EXCEPT !.pc = "o_s6len"])
       ELSE LET e == CHOOSE e \in a.todo : TRUE
                p == e[3] IN
            IF p >= a.L \/ a.vec[p] = 0 \/ HS(a.vec[p]) # e[2] \/ HRole(a.vec[p]) = "T"
            THEN Err(r, a, <<"mismatch", e[1]>>)
            ELSE IF HRole(a.vec[p]) = "C" \/ RecOK(cells, p, e[4], a.vec[p])
            THEN Goto(r, [a EXCEPT !.todo = a.todo \ {e}])
            ELSE IF MutNoMetaReread THEN Finish(r, "corrupt")
            ELSE IF cells[p][0] # a.vec[p] THEN Restart(r, a, NoErr)
            ELSE IF FixDropGone /\ ~Follows(p, e[4], a.vec[p]) THEN Restart(r, a, NoErr)
            ELSE Err(r, a, <<"meta", e[1]>>)
    /\ RUnch

(* Step 6: the length and every header again. *)
OS6Len(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_s6len"
    /\ IF nreg # a.L THEN Restart(r, a, a.err)
       ELSE Goto(r, [a EXCEPT !.pc = "o_s6", !.i = 0])
    /\ RUnch

OS6(r) ==
    LET a == rd[r] IN
    /\ a.pc = "o_s6"
    /\ \E x \in Rd(a.i) :
       IF x # a.vec[a.i] THEN Restart(r, a, a.err)
       ELSE IF a.i + 1 < a.L THEN Goto(r, [a EXCEPT !.i = a.i + 1])
       ELSE IF a.err # NoErr
       THEN IF a.pvec = VecOf(a) /\ a.perr = a.err THEN Finish(r, "corrupt")
            ELSE Restart(r, a, a.err)
       ELSE OpenDone(r, a)
    /\ RUnch

(* §R8.2 step 1: the view's head region's header. *)
FHdr(r) ==
    LET a == rd[r]
        v == view[r] IN
    /\ a.pc = "f_hdr"
    /\ IF cells[v.base][0] # v.bh
       THEN Goto(r, Reopen0(a))
       ELSE Goto(r, [a EXCEPT !.pc = "f_fwd", !.k = v.k, !.ids = <<v.lastId>>])
    /\ RUnch

(* What step 2 found that the refresh may present: a synced view leaves   *)
(* out a final commit with operations (§R2.5).  MarkerDrop: markers at or  *)
(* after a later head's prev_end (a.cut) are dropped.                      *)
NewIds(r, a) ==
    LET all0 == SubSeq(a.ids, 2, Len(a.ids))
        all == IF a.cut = 0 THEN all0 ELSE SelectSeq(all0, LAMBDA id : rec[id].k < a.cut) IN
    IF r \in Pub /\ Len(all) > 0 /\ rec[all[Len(all)]].kind \in Ops
    THEN SubSeq(all, 1, Len(all) - 1) ELSE all

(* Step 2: forward from the view's last record, whose slot must still hold *)
(* it (§12.1's tail comparison).                                           *)
FFwd(r) ==
    LET a == rd[r]
        v == view[r]
        \* Probe5, a view whose open found a change in progress: stop at its
        \* header's prev_end (§R8.2 step 2).
        lim == IF Probe5 /\ v.ip # -1 THEN hi[v.ih].pe - 1 ELSE K
        s == Fwd(cells, v.base, v.bh, a.k, lim, a.ids[Len(a.ids)]) IN
    /\ a.pc = "f_fwd"
    /\ IF cells[v.base][rec[v.lastId].k] # v.lastId
       THEN Goto(r, Reopen0(a))
       ELSE IF s.t = "rec"
       THEN Goto(r, [a EXCEPT !.k = s.next, !.ids = Append(a.ids, s.id)])
       ELSE IF FixRefreshProbe \/ NewIds(r, a) = <<>>
       THEN Goto(r, [a EXCEPT !.pc = "f_len"])
       ELSE Goto(r, [a EXCEPT !.pc = "f_pres"])
    /\ RUnch

(* HSBound: the view holds a bound and the probe took, at its position,    *)
(* the value it was recorded with (MutHSBNoPos: any value).                *)
BoundApplies(v, a) == HSBound /\ v.hbp # -1 /\ (MutHSBNoPos \/ a.vec2[v.hbp] = v.hbv)

(* The parts the Index records step 2 found name that the view has not read. *)
NewParts(r, a) == PartsOf(NewIds(r, a)) \ view[r].pts

(* Step 5: present what step 2 found.  Each location a new record names   *)
(* in a region whose seq the vector lacks has its header read and added    *)
(* (§R8.3); one that no longer holds that seq reopens.  PresentFirst: a    *)
(* later head's Index found by the probe (a.after) opens again after.     *)
FPres(r) ==
    LET a == rd[r]
        v == view[r]
        new == NewIds(r, a)
        cat == Fold(v.cat, new, 1)
        locs == {<<e[2], e[3]>> : e \in cat}
        miss == {l \in locs : HS(v.vec[l[2]]) # l[1] \/ HRole(v.vec[l[2]]) = "T"}
        ok == \A l \in miss : HS(cells[l[2]][0]) = l[1] /\ HRole(cells[l[2]][0]) # "T"
        \* Probe6 (§R8.2 step 6): the probe's values go into the vector.
        vec0 == IF Probe6 THEN [p \in Pos |-> IF p < a.L2 THEN a.vec2[p] ELSE v.vec[p]]
                ELSE v.vec
        vec == [p \in Pos |-> IF \E l \in miss : l[2] = p THEN cells[p][0] ELSE vec0[p]]
        last == IF new = <<>> THEN a.lk ELSE new[Len(new)]
        next == IF a.after THEN Reopen0(a) ELSE Idle(a)
        \* HSBound (§R8.2 step 6): the view keeps its bound while the probe
        \* took the bound's value at its position, and drops it otherwise.
        keepb == ~Probe5 \/ BoundApplies(v, a)
        \* Parts (§R8.2 step 2): the parts a new Index names that the view has
        \* not read, each read with its region's header (one step, as the
        \* headers above); one not there opens again.  Their regions go into
        \* the vector as §R8.3 says.
        newp == NewParts(r, a)
        pok == \A pid \in newp : PartOK(cells, nreg, pid)
        pmiss == {rec[pid].p : pid \in {pid \in newp : \/ HS(v.vec[rec[pid].p]) # rec[pid].seq
                                                       \/ HRole(v.vec[rec[pid].p]) # "C"}}
        gcat == IF Parts THEN GFold(v.gcat, new, 1) ELSE v.gcat IN
    /\ a.pc = "f_pres"
    /\ IF (new # <<>> /\ ~ok) \/ ~pok
       THEN Goto(r, Reopen0(a))
       ELSE /\ view' = Upd(view, r, [v EXCEPT !.k = rec[last].k + 1, !.lastId = last,
                                              !.cat = cat,
                                              !.vec = [p \in Pos |-> IF p \in pmiss THEN cells[p][0]
                                                                     ELSE vec[p]],
                                              !.hb = IF keepb THEN v.hb ELSE 0,
                                              !.hbp = IF keepb THEN v.hbp ELSE -1,
                                              !.hbv = IF keepb THEN v.hbv ELSE 0,
                                              !.pts = v.pts \cup newp, !.gcat = gcat])
            /\ rres' = Upd(rres, r, "ok")
            /\ rbad' = Upd(rbad, r, CheckView(r, cat, new) \cup Behind(r, v) \cup Revived(cat, gcat))
            /\ rd' = Upd(rd, r, next)
            /\ UNCHANGED <<rbq, rops, rseen, rchg, rmv>>
    /\ RUnch

(* Step 3: every header. *)
FLen(r) ==
    LET a == rd[r] IN
    /\ a.pc = "f_len"
    /\ Goto(r, [a EXCEPT !.pc = "f_probe", !.L2 = nreg, !.i = 0, !.vec2 = [p \in Pos |-> 0]])
    /\ RUnch

(* Probe6 (§R8.2 step 3, §R2.8): a read that does not check and whose     *)
(* bytes differ from the view's vector there (zeros past its length)       *)
(* overlapped a write: read again, up to ReReads times, until a read       *)
(* checks or equals the vector's bytes, else open again.  The value taken  *)
(* is the last read.  MutReReadHdrOnly: read again only where the vector   *)
(* held a header that checks; any other read that does not check is free. *)
FProbe(r) ==
    LET a == rd[r]
        vv == view[r].vec[a.i] IN
    /\ a.pc = "f_probe"
    /\ \E x \in Rd(a.i) :
       IF a.pass2 /\ x # a.vec2[a.i]
       THEN Goto(r, Reopen0(a))
       ELSE IF Probe6 /\ x <= 0 /\ x # vv /\ (MutReReadHdrOnly => vv > 0)
       THEN IF a.rr < ReReads THEN Goto(r, [a EXCEPT !.rr = a.rr + 1])
            ELSE Goto(r, Reopen0(a))
       ELSE Goto(r, [a EXCEPT !.vec2[a.i] = x, !.i = a.i + 1, !.rr = 0,
                              !.pc = IF a.i + 1 < a.L2 THEN "f_probe" ELSE "f_len2"])
    /\ RUnch

(* FixIPHdr2's steps follow the probe (FIpIdx, below). *)
IPSplit(r) == Probe5 /\ FixIPHdr2 /\ On("ipidx") /\ view[r].ip # -1

(* After a pass.  "len2": the length again, and the headers of positions   *)
(* it adds (the writer grows the file before it writes a header there).    *)
(* "pass2": every header a second time; any difference opens again.  Two  *)
(* equal reads of a position do not mean its header held still between     *)
(* them: a dropped header page evicted returns to the durable header, and  *)
(* a cold region opened, closed and punched goes 0, h, 0.  What the second *)
(* pass relies on is narrower: a completed change's header is durable, so  *)
(* it leaves its position only when the region is freed, which needs a    *)
(* later completed change.  In reg_probe_onepass's pattern (two changes  *)
(* during one pass) hiding a completed change from both passes takes four  *)
(* changes during them; not shown within the bounds.  Neither ABA case    *)
(* hides one: an evicted header was never synced; a cold header is no head.*)
FLen2(r) ==
    LET a == rd[r] IN
    /\ a.pc = "f_len2"
    /\ IF On("len2") /\ nreg > a.L2 /\ ~a.pass2
       THEN Goto(r, [a EXCEPT !.pc = "f_probe", !.L2 = nreg])
       ELSE IF On("len2") /\ nreg # a.L2 THEN Goto(r, Reopen0(a))
       ELSE IF On("pass2") /\ ~a.pass2 THEN Goto(r, [a EXCEPT !.pc = "f_probe", !.i = 0, !.pass2 = TRUE])
       ELSE IF IPSplit(r) THEN Goto(r, [a EXCEPT !.pc = IF MutIPHdrFirst THEN "f_iphdr" ELSE "f_ipidx"])
       ELSE Goto(r, [a EXCEPT !.pc = "f_eval"])
    /\ RUnch

(* FixIPHdr2 (round 7's form of the fix for R1): after the probe, read the *)
(* in-progress change's Index, then that position's header again; open     *)
(* again if the header is no longer the view's in-progress header (a mixed *)
(* read included: it is a header that changed).  MutIPHdrFirst reads the   *)
(* header first.                                                           *)
FIpIdx(r) ==
    LET a == rd[r]
        v == view[r] IN
    /\ a.pc = "f_ipidx"
    /\ Goto(r, [a EXCEPT !.ipok = IndexOK(cells, v.ip, v.ih),
                         !.pc = IF MutIPHdrFirst THEN "f_eval" ELSE "f_iphdr"])
    /\ RUnch

FIpHdr(r) ==
    LET a == rd[r]
        v == view[r] IN
    /\ a.pc = "f_iphdr"
    /\ \E x \in Rd(v.ip) :
       IF x # v.ih THEN Goto(r, Reopen0(a))
       ELSE Goto(r, [a EXCEPT !.pc = IF MutIPHdrFirst THEN "f_ipidx" ELSE "f_eval"])
    /\ RUnch

(* Steps 4 and 5.  A later head naming the view's region as prev_seq with  *)
(* a prev_end before a record the view holds or step 2 found opens again  *)
(* (MarkerDrop: unless every such record is a marker, which is dropped).   *)
(* A later head whose Index checks opens again ("idxhdr": so does one     *)
(* whose header, read again after its Index, changed); PresentFirst does  *)
(* this after presenting.  "own": the view's own header in the probe must *)
(* be the view's.  "tail" (with FixDropGone): the view's last record and  *)
(* what step 2 found, read again after the probe, must still be there (a  *)
(* failed commit's dropped page evicted; the header that excluded it may  *)
(* have been evicted before the probe read it).                            *)
FEval(r) ==
    LET a == rd[r]
        v == view[r]
        vs == HS(v.bh)
        later == {p \in 0..(a.L2 - 1) : HRole(a.vec2[p]) = "H" /\ HS(a.vec2[p]) > vs}
        nexts == {p \in later : hi[a.vec2[p]].ps = vs}
        cut == IF nexts = {} THEN 0 ELSE Min({hi[a.vec2[p]].pe : p \in nexts})
        past == {i \in 1..Len(a.ids) : cut # 0 /\ rec[a.ids[i]].k >= cut}
        \* The draft: open again if the view holds a commit past cut.  This
        \* looks only at the view's last record and what step 2 found: records
        \* lie in slot order, so a commit of the view past cut is either the
        \* view's last record or followed by one (a marker or a commit, also
        \* past cut); and the writer writes a marker only after a commit whose
        \* sync returned, which prev_end (FixPrevEnd) never falls before.  So a
        \* commit of the view past cut is the last record, or after it.
        \* NoHidden checks this.
        left == \E i \in past : ~MarkerDrop \/ rec[a.ids[i]].kind # "M"
        moved == \E p \in later : \/ IndexOK(cells, p, a.vec2[p])
                                   \/ (On("idxhdr") /\ cells[p][0] # a.vec2[p])
        own == On("own") /\ v.base < a.L2 /\ a.vec2[v.base] # v.bh
        gone == FixDropGone /\ On("tail")
                /\ \E i \in 1..Len(a.ids) : cells[v.base][rec[a.ids[i]].k] # a.ids[i]
        \* The view's last record after its markers are dropped: the record
        \* before the cut, read now.
        lk == IF past # {} /\ rec[v.lastId].k >= cut THEN cells[v.base][cut - 1] ELSE v.lastId
        \* Probe5 (§R8.2 step 4): a header or tombstone with head_seq above
        \* the view's h (MutNoHeadSeq: a head header with seq above h), or
        \* ("ipidx") the in-progress change's Index, read after the pass,
        \* now checks.
        \* HSBound: while the bound's position holds the value the open read
        \* there, the threshold is the bound (MutHSBNoPos: whatever it holds).
        thr == IF BoundApplies(v, a) THEN v.hb ELSE v.hh
        above == \E p \in 0..(a.L2 - 1) :
                    /\ a.vec2[p] > 0
                    /\ IF MutNoHeadSeq THEN HRole(a.vec2[p]) = "H" /\ HS(a.vec2[p]) > thr
                       ELSE hi[a.vec2[p]].hs > thr
        ipdone == On("ipidx") /\ v.ip # -1
                  /\ IF FixIPHdr2 THEN a.ipok
                     ELSE IndexOK(cells, v.ip, v.ih) \/ (FixIPHdr /\ cells[v.ip][0] # v.ih)
        \* Probe6, §R8.2 step 4's second bullet, a header the view holds is
        \* gone: (a) the probe's value at the view's head position, or at its
        \* in-progress position, is not that header; (b) the probe took, at
        \* any position, a header or tombstone with seq v or h and another
        \* nonce (a seq issued again).
        goneA == Probe6 /\ ~MutNoGoneA
                 /\ (a.vec2[v.base] # v.bh \/ (v.ip # -1 /\ a.vec2[v.ip] # v.ih))
        goneB == Probe6 /\ ~MutNoGoneB
                 /\ \E p \in 0..(a.L2 - 1) : /\ a.vec2[p] > 0
                                           /\ HS(a.vec2[p]) \in {vs, v.hh}
                                           /\ a.vec2[p] \notin {v.bh, v.ih} IN
    /\ a.pc = "f_eval"
    /\ IF Probe5
       THEN IF above \/ ipdone \/ gone \/ goneA \/ goneB THEN Goto(r, Reopen0(a))
            ELSE Goto(r, [a EXCEPT !.pc = "f_pres", !.cut = 0, !.after = FALSE,
                                   !.lk = v.lastId])
       ELSE IF left \/ own \/ gone \/ (moved /\ ~PresentFirst) \/ lk = 0
       THEN Goto(r, Reopen0(a))
       ELSE Goto(r, [a EXCEPT !.pc = "f_pres", !.cut = IF past # {} THEN cut ELSE 0,
                              !.after = moved, !.lk = lk])
    /\ RUnch

(* §R8.3: read the blob, check its CRC, then read its region's header.    *)
BBlob(r) ==
    LET a == rd[r]
        e == LocOf(view[r].cat, a.x)
        crc == BlobIs(cells, e[3], e[4], a.x) IN
    /\ a.pc = "b_blob"
    /\ IF MutNoBlobHdr
       THEN Finish(r, IF crc THEN "ok" ELSE "corrupt")
       ELSE Goto(r, [a EXCEPT !.pc = "b_hdr", !.crc = crc])
    /\ RUnch

SameHdr(h, vh) == IF MutNoNonce THEN h # 0 /\ HS(h) = HS(vh) ELSE h = vh

BHdr(r) ==
    LET a == rd[r]
        e == LocOf(view[r].cat, a.x)
        p == e[3]
        vh == view[r].vec[p]
        same == SameHdr(cells[p][0], vh) /\ HS(vh) = e[2]
        gone == FixDropGone /\ HRole(vh) = "H" /\ ~Follows(p, e[4], vh)
        res == IF same THEN (IF a.crc THEN "ok" ELSE IF gone THEN "evicted" ELSE "corrupt")
               ELSE "evicted" IN
    /\ a.pc = "b_hdr"
    /\ rres' = Upd(rres, r, res)
    /\ rbq' = Upd(rbq, r, rbq[r] \/ (res = "evicted" /\ p \notin rmv[r] /\ ~gone))
    /\ rd' = Upd(rd, r, Idle(a))
    /\ UNCHANGED <<view, rbad, rops, rseen, rchg, rmv>>
    /\ RUnch

ReaderStep(r) ==
    \/ StartOp(r) \/ OLen(r) \/ OHdr(r) \/ OPick(r) \/ OSrch(r) \/ OReIdx(r) \/ OLog(r)
    \/ OMeta(r) \/ OS6Len(r) \/ OS6(r) \/ FHdr(r) \/ FFwd(r) \/ FPres(r) \/ FLen(r)
    \/ FProbe(r) \/ FLen2(r) \/ FIpIdx(r) \/ FIpHdr(r) \/ FEval(r) \/ BBlob(r) \/ BHdr(r)

(* The cap reached (§R6.3, "The cap"): the writer stops with the last     *)
(* error, leaving its held headers to the next writer open.                *)
CapStop ==
    /\ Capped /\ Live /\ w.pc = "idle"
    /\ w' = [w EXCEPT !.pc = "down"]
    /\ g' = [g EXCEPT !.capped = TRUE]
    /\ UNCHANGED <<fileVars, tabVars, rVars>>
    /\ HWNext

-----------------------------------------------------------------------------
WriterOp ==
    \/ AddItem
    \/ \E x \in Items(w.cat) : DropItem(x) \/ CarryItem(x) \/ CopyBlob(x)
    \/ \E cp \in w.copy : MoveItem(cp)
    \/ Marker \/ CommitSyncOK \/ CommitSyncBad
    \/ Grow \/ StartChange \/ StartRetry \/ IdxRetry \/ OpenReadBack \/ HdrWrite \/ HSyncOK \/ ChangeSyncBad \/ IdxWrite \/ ISyncOK
    \/ OpenCold \/ ColdSyncOK \/ ColdSyncBad
    \/ \E p \in Pos : Free(p)
    \/ TombSync
    \/ Close \/ CloseSync
    \/ \E q \in {0} \cup w.pt : PartWrite(q)
    \/ PartSync \/ CloseCold \/ LogIndex \/ LogSync
    \/ \E t \in w.tq : TailPunch(t)

WriterStep ==
    \/ CapStop
    \/ ~(Capped /\ w.pc = "idle") /\ WriterOp
    \/ Kill \/ Power \/ Reopen
    \/ \E d \in dropped : Evict(d)

Next == WriterStep \/ \E r \in Readers : ReaderStep(r)

Spec == Init /\ [][Next]_vars

WriterInFlight == CommitSyncOK \/ CommitSyncBad \/ OpenReadBack \/ HdrWrite \/ HSyncOK \/ ChangeSyncBad
                  \/ IdxWrite \/ ISyncOK \/ ColdSyncOK \/ ColdSyncBad \/ CloseSync \/ TombSync
                  \/ PartSync \/ LogSync
FairSpec == Spec /\ WF_vars(WriterInFlight)
                 /\ \A r \in Readers : WF_vars(ReaderStep(r) /\ rd[r].pc # "idle")

-----------------------------------------------------------------------------
(* Invariants. *)

(* Search shaping for two mutation configs whose counterexamples lie     *)
(* about 35 steps deep, too deep for a breadth-first search of the whole  *)
(* space.  A state constraint only prunes states, so a counterexample      *)
(* found under it is a behaviour of Spec.  Each lets a reader's open run    *)
(* only while the writer is idle after its fourth record, and its other     *)
(* operation only at one later point.                                       *)
ShapeOps(nOpen, nOther) ==
    \A r \in Readers :
        /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => (w.pc = "idle" /\ nextR = nOpen)
        /\ (rd[r].op \notin {"open", "-"} /\ rd[r].pc # "idle") => nextR = nOther
(* reg_mut_hdrafterindex: a blob moved to a cold region, the region closed *)
(* by a failed Blobs sync, freed with a failed punch, and reused as a head *)
(* (the 10th record write is that head's Index); region 0 stays in use.    *)
ShapeHdrAfterIndex == ShapeOps(5, 10) /\ 0 \in w.use
(* reg_mut_nononce: the read after the second writer open's Index.        *)
ShapeNoNonce == ShapeOps(5, 6)
(* The second header pass (reg_probe_onepass): an open of the Index alone;  *)
(* one refresh, started while a change's header is synced and its Index   *)
(* not yet written; no blob reads.                                         *)
ShapeTwoHop ==
    \A r \in Readers :
        /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => (w.pc = "idle" /\ nextR = 2)
        /\ rd[r].pc = "f_hdr" => (w.pc = "idx" /\ nextR = 3)
        /\ rd[r].op # "read"

(* Round 3's shapes.  A reader opens only while the writer is idle in     *)
(* region pOpen after record nOpen - 1, and starts its refresh only while  *)
(* the writer is idle in region pRef after record nRef - 1; no blob reads. *)
ShapeAt(pOpen, nOpen, pRef, nRef) ==
    \A r \in Readers :
        /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => (w.pc = "idle" /\ w.p = pOpen /\ nextR = nOpen)
        /\ rd[r].pc = "f_hdr" => (w.pc = "idle" /\ w.p = pRef /\ nextR = nRef)
        /\ rd[r].op # "read"
(* The i-th head header written (tombstones and cold headers not counted). *)
HeadNo(h) == Cardinality({j \in 1..h : hi[j].role = "H"})
(* The journal's round-5 hand trace (draft "Round 5: ABA-proof headers"),  *)
(* with K = 2 (one record a region): heads at positions 0, 1, 2, 3, 1, 0;  *)
(* records Index, C, Index, C, Index, C (fails: X), Index, K, Index, K,   *)
(* Index.                                                                  *)
(* Only X's sync fails (a retried change repeats a position, which the    *)
(* head order excludes).  The view is region 2's log; the refresh starts   *)
(* once the change into position 3 has completed.                          *)
F1Heads == <<0, 1, 2, 3, 1, 0>>
F1Kinds == <<"I", "C", "I", "C", "I", "C", "I", "K", "I", "K", "I">>
ShapeF1 ==
    /\ \A h \in 1..(nextH - 1) : hi[h].role \in {"H", "T"}
    /\ \A h \in 1..(nextH - 1) : hi[h].role = "H" =>
                                       HeadNo(h) <= 6 /\ hi[h].p = F1Heads[HeadNo(h)]
    /\ \A id \in 1..(nextR - 1) : id <= 11 /\ rec[id].kind = F1Kinds[id]
    /\ w.ab => nextR \in {7, 8}
    /\ ShapeAt(2, 6, 3, 8)
(* The view left behind (TailSure without tombstones): heads at 0, 1, 2,  *)
(* 0; the view is region 1's log; the refresh starts once the writer has   *)
(* committed in region 2.                                                   *)
ShapeLag == /\ \A h \in 1..(nextH - 1) : hi[h].role = "H" =>
                                           HeadNo(h) <= 4 /\ hi[h].p = <<0, 1, 2, 0>>[HeadNo(h)]
            /\ ShapeAt(1, 5, 2, 7)
(* An open that finds a change in progress (its header synced, its Index  *)
(* not yet written), then refreshes at any time.                           *)
ShapeIP == \A r \in Readers :
              /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => w.pc = "idx"
              /\ rd[r].op # "read"

(* reg_tomb_mut_punchfirst and its control: an open while a MoveBlobs's   *)
(* sync is pending (a plain view takes it), no refresh, and a blob read    *)
(* after the sixth record write (the next change's Index).                 *)
ShapePF == \A r \in Readers :
              /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => (w.pc = "sync" /\ rec[w.cur].kind = "V")
              /\ rd[r].op # "refresh"
              /\ (rd[r].op = "read" /\ rd[r].pc # "idle") => nextR = 6

(* An open only while a change is in progress (its header written, synced *)
(* or not, its Index not synced): the seq question across a writer open.  *)
ShapeIPAny == \A r \in Readers :
                 /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => w.n # -1
                 /\ rd[r].op # "read"

(* reg_r3_present_first_nonempty: a refresh presents only when step 2   *)
(* found records, so a counterexample presents a non-empty set.            *)
ShapeNonEmptyPresent == \A r \in Readers : rd[r].pc = "f_pres" => NewIds(r, rd[r]) # <<>>

(* Round 4.  The hazard of the round-6 review's trace (draft §R8.2, "A    *)
(* read that overlaps a write"), one record a region.  The review's own    *)
(* positions (a free B before A, the writer changing into A) cannot occur: *)
(* §R6.3 takes the lowest free position, and a B freed after A's header    *)
(* has head_seq at least A's seq.  Here the later head lands past the      *)
(* probe's length read instead.  The view is region 0's (V); A = 1 grows   *)
(* after the view's open, so the view's vector has zeros there; X, V's     *)
(* commit, fails and survives the change into A (failed tail punch).  The  *)
(* refresh starts once that change has completed; the writer grows to 2,   *)
(* changes into it, and writes A's tombstone.  Headers: V, A, 2, A's       *)
(* tombstone; records: Index, X, A's Index, a commit that fills A, 2's   *)
(* Index.                                                                  *)
MixSeq == <<<<"H", 0>>, <<"H", 1>>, <<"H", 2>>, <<"T", 1>>>>
ShapeMix == /\ \A h \in 1..(nextH - 1) : h <= 4 /\ <<hi[h].role, hi[h].p>> = MixSeq[h]
            /\ \A id \in 1..(nextR - 1) : id <= 5 /\ rec[id].kind = <<"I", "C", "I", "C", "I">>[id]
            /\ ShapeAt(0, 2, 1, 4)

(* Round 4.  A seq issued again (draft §R8.2, "A `seq` issued again"),    *)
(* two positions, one record a region.  Region 0 is left after a failed   *)
(* commit, region 1 too; region 0 is freed (tombstone) and the change into *)
(* it writes a header whose sync fails (PageDrop: the page may be dropped).*)
(* A reader opens only while a change is in progress, so its h can be that *)
(* header's seq.  A kill, an eviction and a writer open can then issue the *)
(* seq again, with a new nonce, at position 0.  The refresh starts only    *)
(* once the next writer has written its head header.  Headers: 0, 1, 0's tombstone, the failed head *)
(* at 0, the next writer's head at 0; records: Index, a failed commit,     *)
(* 1's Index, a failed commit, the new head's Index.                       *)
ReSeq == <<<<"H", 0>>, <<"H", 1>>, <<"T", 0>>, <<"H", 0>>, <<"H", 0>>>>
ShapeReissue ==
    /\ \A h \in 1..(nextH - 1) : h <= 5 /\ <<hi[h].role, hi[h].p>> = ReSeq[h]
    /\ \A id \in 1..(nextR - 1) : id <= 5 /\ rec[id].kind = <<"I", "C", "I", "C", "I">>[id]
    /\ \A r \in Readers :
          /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => w.n # -1
          /\ rd[r].pc = "f_hdr" => g.opens = 1 /\ nextH = 6
          /\ rd[r].op # "read"
(* A check that a shape reaches what it is for: no head header has the    *)
(* seq of a reader's view's in-progress header with another nonce while    *)
(* that reader holds the view.  Expected to fail: a trace to a seq issued  *)
(* again that a view has seen.                                              *)
NoReissueSeen == \A r \in Readers :
                    view[r].ok /\ view[r].ih > 0 =>
                       ~\E h \in 1..(nextH - 1) : /\ hi[h].role = "H" /\ h # view[r].ih
                                                /\ hi[h].seq = HS(view[r].ih)

(* Round 4, HSBound: an open whose vector holds a value with head_seq     *)
(* above its h.  Three positions, one record a region: regions 0 and 1     *)
(* left after failed commits; the change into a growth position 2 writes a *)
(* header whose sync fails (its page may be dropped); region 0 is freed,   *)
(* its tombstone carrying that header's seq as head_seq.  A reader opens   *)
(* only after the tombstone, before any later header, with that header's   *)
(* page evicted; then anything.                                            *)
HSBSeq == <<<<"H", 0>>, <<"H", 1>>, <<"H", 2>>, <<"T", 0>>>>
ShapeHSB ==
    /\ \A h \in 1..(nextH - 1) : h <= 6 /\ (h <= 4 => <<hi[h].role, hi[h].p>> = HSBSeq[h])
    /\ \A id \in 1..(nextR - 1) : id <= 6 /\ (id <= 4 => rec[id].kind = <<"I", "C", "I", "C">>[id])
    /\ \A r \in Readers :
          /\ (rd[r].op = "open" /\ rd[r].pc # "idle") => nextH = 5 /\ cells[2][0] = 0
          /\ rd[r].op # "read"
(* The bound applies: no view carries one.  Expected to fail.              *)
NoBound == \A r \in Readers : view[r].hbp = -1
(* The bound decides a refresh: it presents while the bound applies and    *)
(* the probe took a value with head_seq above h (without the bound it      *)
(* would open again), with no new records (so FPres presents rather than  *)
(* reopening on a missing one).  Expected to fail.                         *)
NoBoundDecides == \A r \in Readers :
                     ~(/\ rd[r].pc = "f_pres" /\ BoundApplies(view[r], rd[r])
                       /\ NewIds(r, rd[r]) = <<>>
                       /\ \E p \in 0..(rd[r].L2 - 1) : /\ rd[r].vec2[p] > 0
                                                     /\ hi[rd[r].vec2[p]].hs > view[r].hh)

(* The reachability witnesses, each with its shape inside: TLC checks an   *)
(* invariant on every state it generates, a state the constraint then     *)
(* prunes included, so a witness must hold outside its shape.              *)
ReissueWitness == ShapeReissue => NoReissueSeen
BoundWitness == ShapeHSB => NoBound
BoundDecidesWitness == ShapeHSB => NoBoundDecides

(* Round 6.  "For the model" item 18: the moved retry moved twice, two      *)
(* positions held for the change's failed header attempts and a third      *)
(* attempt's header written elsewhere.  Expected to fail.                  *)
NoSecondMove == ~(Cardinality(w.hp) >= 2 /\ w.n # -1 /\ w.n \notin w.hp)
(* Its shape: a reader opens only while the writer holds a position for a *)
(* failed header attempt of the change in progress.                        *)
ShapeMove == \A r \in Readers : (rd[r].op = "open" /\ rd[r].pc # "idle") => w.hp # {}
SecondMoveWitness == ShapeMove => NoSecondMove
(* MoveBack "held": a reader opens only while the writer holds two         *)
(* positions for failed header attempts (before or during the write back   *)
(* over the first).                                                         *)
ShapeBack == \A r \in Readers :
                (rd[r].op = "open" /\ rd[r].pc # "idle") => Cardinality(w.hp) >= 2
(* Item 19: the writer stopped at the cap, a writer open completed the     *)
(* change elsewhere, and every region but the base reads a tombstone or    *)
(* nothing: the held headers were freed.  Expected to fail.               *)
NoCapDone == ~(/\ g.capped /\ g.opens >= 1 /\ w.pc = "idle" /\ ~NeedChange /\ w.n = -1
               /\ \A p \in (0..(nreg - 1)) \ {w.p} : HRole(cells[p][0]) # "H")
CapWitness == NoCapDone
(* Item 20's shape: a reader opens only before the writer open, while a  *)
(* change is in progress or the writer holds a failed attempt's position, *)
(* and refreshes only after the writer open.                               *)
ShapeReissue3 == \A r \in Readers :
                    /\ (rd[r].op = "open" /\ rd[r].pc # "idle")
                          => (g.opens = 0 /\ (w.n # -1 \/ w.hp # {}))
                    /\ rd[r].pc = "f_hdr" => g.opens = 1
                    /\ rd[r].op # "read"
(* Item 20: a header or tombstone written after the view's headers, with  *)
(* the seq of the view's base or in-progress header (or its h), at a       *)
(* position that is neither the view's base nor its in-progress position, *)
(* while the view is held: what gone check (b) is for.  Expected to fail. *)
NoReissueThird ==
    \A r \in Readers :
        view[r].ok =>
            ~\E h \in 1..(nextH - 1) :
                /\ hi[h].role \in {"H", "T"} /\ h > view[r].bh /\ h > view[r].ih
                /\ hi[h].seq \in {HS(view[r].bh), view[r].hh}
                /\ hi[h].p # view[r].base /\ hi[h].p # view[r].ip
ReissueThirdWitness == ShapeReissue3 => NoReissueThird
(* The same with the writer frozen during the reader's open (no step but a *)
(* kill, an eviction or growth: any other step leaves "idle"), so that two *)
(* failed header attempts at two positions cannot both fall inside the     *)
(* open (reg_r6_move2_sound's path); the refresh's ViewsSound then checks   *)
(* gone check (b) alone.                                                    *)
ShapeReissue3F == /\ ShapeReissue3
                  /\ \A r \in Readers : (rd[r].op = "open" /\ rd[r].pc # "idle")
                                          => w.pc \in {"idle", "down"}
ReissueThirdWitnessF == ShapeReissue3F => NoReissueThird

(* Parts witnesses, each expected to fail.  NoPartFreed: a part that a    *)
(* synced Index named is gone from its slot (freed) with no writer open,   *)
(* so the live writer freed it after a region change.  NoAdopt: a writer  *)
(* open's base log holds an Index naming parts whose sync failed.         *)
(* NoHoldBinds: below.                                                     *)
(* NoDeadDrop, NoDeadMove: an Index marks dead the entry of an item it no *)
(* longer holds (dropped), or holds at another location (moved).           *)
(* NoRewrite: a synced Index names a part that replaced another (§R7.4    *)
(* step 5).  NoRefreshPart: a refresh presents having read a part its     *)
(* view had not.                                                           *)
NoPartFreed == ~\E pid \in 1..(nextR - 1) :
                  /\ rec[pid].kind = "P" /\ g.opens = 0
                  /\ \E id \in synced : rec[id].kind = "I" /\ pid \in rec[id].pt
                  /\ cells[rec[pid].p][rec[pid].k] # pid
NoAdopt == ~g.adopted
(* NoOpenKeepsPart: a writer open kept a region for a part an Index in    *)
(* the base's log names (§R6.4).                                           *)
NoOpenKeepsPart == ~g.okp
(* NoHoldBinds: a part a failed Index named is in a held region that no   *)
(* other rule keeps (not live, not pending, not the open cold region).    *)
NoHoldBinds == ~\E id \in g.fidx : \E pid \in rec[id].pt :
                  /\ rec[pid].p \in w.held /\ rec[pid].p # w.c
                  /\ pid \notin w.lp /\ pid \notin w.pt
NoDeadDrop == ~\E id \in 1..(nextR - 1) :
                 rec[id].kind = "I" /\ \E d \in rec[id].dead : ~Has(rec[id].full, d[2][1])
NoDeadMove == ~\E id \in 1..(nextR - 1) :
                 rec[id].kind = "I" /\ \E d \in rec[id].dead : Has(rec[id].full, d[2][1])
NoRewrite == ~\E id \in synced : rec[id].kind = "I" /\ \E pid \in rec[id].pt : rec[pid].x # 0
(* NoCloseParts: a close's Index naming parts is written while the crash *)
(* and the writer open are both still to come.  NoOpenPartGone: an open's  *)
(* next part read (OMeta) finds the part's region header as its vector     *)
(* says but the part gone from its slot (freed): the open starts again or *)
(* fails.  NoSameRetry: a change's retry syncs again the very Index record *)
(* whose sync failed, one that names parts (IdxSame).                      *)
NoCloseParts == ~(/\ w.pc = "xsync" /\ g.crashes = 0 /\ g.opens = 0
                  /\ rec[cells[w.p][w.k]].pt # {})
NoOpenPartGone == \A r \in Readers :
                     ~(/\ rd[r].pc = "o_meta" /\ rd[r].pts # {}
                       /\ LET pid == CHOOSE x \in rd[r].pts : TRUE
                              q == rec[pid] IN
                          /\ q.p < rd[r].L /\ HS(rd[r].vec[q.p]) = q.seq
                          /\ HRole(rd[r].vec[q.p]) = "C" /\ cells[q.p][q.k] # pid)
NoSameRetry == ~(w.pc = "isync" /\ w.n # -1 /\ cells[w.n][1] \in g.fidx)
NoRefreshPart == \A r \in Readers :
                    ~(/\ rd[r].pc = "f_pres" /\ NewParts(r, rd[r]) # {}
                      /\ \A pid \in NewParts(r, rd[r]) : PartOK(cells, nreg, pid))

(* §R7.2's Index hold, writer side (IdxHold): while the writer is live, *)
(* every region an Index names is in use (not freed), for each Index that *)
(* is in the file under the header it was written under, and is the       *)
(* base's (its log's, or one whose sync failed) or a change's not yet     *)
(* excluded (a header seq above the base's).  For an Index whose sync     *)
(* failed this is the question whether it needs a hold of its own.         *)
HoldKept == Live => \A id \in 1..(nextR - 1) :
               LET r == rec[id] IN
               (/\ r.kind = "I" /\ cells[r.p][r.k] = id /\ cells[r.p][0] = r.h
                /\ (r.h = w.h \/ HS(r.h) > HS(w.h)))
               => RefRegs(r) \cup PartRegs(r.pt) \subseteq w.use

(* IdxHold's witness for a log Index: with the writer idle, an Index in   *)
(* the base's log (slot 2 or later) names a region that is in use, not    *)
(* the base, the change in progress or the open cold region, not named   *)
(* by the catalog, by a part the log names or by the base's first Index,  *)
(* and not held.  It does not exclude another log Index naming the region *)
(* or a writer open's w.li; reg_p_log has no writer open.  Expected to    *)
(* fail.                                                                   *)
NoLogHoldBinds ==
    ~(/\ Live /\ w.pc = "idle"
      /\ \E a \in 1..(nextR - 1) :
            /\ rec[a].kind = "I" /\ rec[a].h = w.h /\ rec[a].k > 1
            /\ cells[rec[a].p][rec[a].k] = a /\ cells[rec[a].p][0] = w.h
            /\ \E q \in RefRegs(rec[a]) :
                  /\ q \in w.use \ {w.p, w.n, w.c}
                  /\ q \notin {e[3] : e \in w.cat} \cup PartRegs(w.lp) \cup w.held
                  /\ ~\E j \in 1..(nextR - 1) :
                        /\ rec[j].kind = "I" /\ rec[j].h = w.h /\ rec[j].k = 1
                        /\ cells[rec[j].p][1] = j /\ cells[rec[j].p][0] = w.h
                        /\ q \in RefRegs(rec[j]))

(* The w.hf guard (a header retry goes to step 2, past the parts, §R6.3): *)
(* before any writer open, a change's Index being synced names no part in *)
(* a cold region whose header was written after one of that change's      *)
(* failed header attempts (a header at a held position, w.hp, with a seq  *)
(* above the base's).  A writer open is left out: one that completes a    *)
(* change in progress may write parts before its header (§R12).            *)
NoLateCold ==
    ~(/\ w.pc = "isync" /\ g.opens = 0
      /\ \E pid \in rec[cells[w.n][1]].pt : \E h \in 1..(nextH - 1) :
            /\ hi[h].role = "H" /\ hi[h].p \in w.hp /\ hi[h].seq > HS(w.h)
            /\ hi[h].seq < rec[pid].seq)

(* reg_p_rewrite_read: the reader opens only after the seventh record     *)
(* write (nextR = 8; any record can be the seventh) with no change in     *)
(* progress (so a change's Index among them is durable).                   *)
ShapeRewrite == \A r \in Readers : (rd[r].op = "open" /\ rd[r].pc # "idle") => (nextR = 8 /\ w.n = -1)

(* HoldKept's case for a failed Index: with the writer idle, an Index    *)
(* whose sync failed (in the file under its header, not durable) names   *)
(* inline a region that is neither its own nor the base.  Expected to    *)
(* fail.                                                                   *)
NoFailInline ==
    ~(/\ Live /\ w.pc = "idle"
      /\ \E id \in 1..(nextR - 1) :
            /\ rec[id].kind = "I" /\ id \notin synced
            /\ cells[rec[id].p][rec[id].k] = id /\ cells[rec[id].p][0] = rec[id].h
            /\ (rec[id].h = w.h \/ HS(rec[id].h) > HS(w.h))
            /\ \E q \in {e[3] : e \in rec[id].cat} : q \notin {rec[id].p, w.p})

(* IdxHold witnesses, each expected to fail.  NoHoldRelease: an Index in a *)
(* base's log names an item in another region inline; a later commit in   *)
(* that base drops it; the next change's Index (durable) names nothing in *)
(* that region; the region is then freed (a tombstone with a later seq).  *)
NoHoldRelease ==
    ~\E id \in synced, kd \in synced, j \in synced, t \in 1..(nextH - 1) :
        /\ rec[id].kind = "I" /\ rec[kd].kind = "K" /\ rec[kd].h = rec[id].h
        /\ rec[kd].num > rec[id].num
        /\ rec[j].kind = "I" /\ rec[j].k = 1 /\ hi[rec[j].h].ps = rec[id].seq
        /\ \E e \in TIdxCat(Tb, rec[id]) :
              /\ e[1] = rec[kd].x /\ e[3] # rec[id].p
              /\ e[3] \notin RefRegs(rec[j]) \cup PartRegs(rec[j].pt)
              /\ hi[t].role = "T" /\ hi[t].p = e[3] /\ hi[t].seq > rec[j].seq
(* §R12, "region change: parts and header synced, the new Index not": a   *)
(* writer open found that change in progress (g.oh) and completed it at   *)
(* another position (the base is a later head with the same prev_seq);  *)
(* a part synced before that change's header, named by no durable Index, *)
(* and no Index of the attempt failed.  NoOpenRedoFailed: the next row,   *)
(* the attempt's Index, naming parts, failed its sync and was not adopted *)
(* (the change completed elsewhere).                                       *)
OpenRedo == /\ g.oh # 0 /\ Live /\ w.n = -1 /\ ~w.ab /\ w.h > g.oh /\ hi[w.h].ps = hi[g.oh].ps
            /\ hi[g.oh].p # w.p
NoOpenRedoParts == ~(/\ OpenRedo
                     /\ ~\E id \in g.fidx : rec[id].h = g.oh
                     /\ \E pid \in synced : /\ rec[pid].kind = "P" /\ rec[pid].h < g.oh
                                            /\ ~\E id \in synced : rec[id].kind = "I" /\ pid \in rec[id].pt)
NoOpenRedoFailed == ~(OpenRedo /\ \E id \in g.fidx : rec[id].h = g.oh)
(* §R12, "a part rewritten ...": a durable Index names a part that        *)
(* replaced another, and the replaced part's region holds a tombstone     *)
(* written after a writer open (NoRewriteOpenFree), or a reader's view    *)
(* holds the rewritten part, named by a durable Index, while that region  *)
(* holds a tombstone (NoRewriteReadFree).  g.odur: the log the writer open *)
(* read was durable before it.                                              *)
RewriteFreed(pid, after) ==
    /\ rec[pid].kind = "P" /\ rec[pid].x # 0
    /\ HRole(cells[rec[rec[pid].x].p][0]) = "T" /\ HS(cells[rec[rec[pid].x].p][0]) > after
NoRewriteOpenFree == ~(/\ g.opens >= 1 /\ g.odur
                       /\ \E id \in synced : /\ rec[id].kind = "I" /\ rec[id].seq <= g.oseq
                                             /\ \E pid \in rec[id].pt : RewriteFreed(pid, g.oseq))
NoRewriteReadFree == \A r \in Readers :
                        ~(/\ view[r].ok
                          /\ \E id \in synced : /\ rec[id].kind = "I"
                                                /\ \E pid \in rec[id].pt \cap view[r].pts : RewriteFreed(pid, 0))

(* TailLate's witness: a reader's operation in progress while a commit   *)
(* after the change is in the new head and the left region's tail punch,  *)
(* still queued, has records to remove (a failed commit or a marker past  *)
(* prev_end).                                                               *)
NoLateTail == ~(/\ w.k > 2 /\ \E r \in Readers : rd[r].pc # "idle"
                /\ \E t \in w.tq : \E s \in RecSlots : s >= t[2] /\ cells[t[1]][s] # 0)

(* TailLate's second witness: an idle (or closed) writer whose queued   *)
(* tail punch would remove a record, its position still holding the left *)
(* header.  It shows a late punch that removes something.                *)
NoTailCut == ~(/\ w.pc \in {"idle", "closed"}
               /\ \E t \in w.tq : /\ cells[t[1]][0] = t[3]
                                /\ \E s \in RecSlots : s >= t[2] /\ cells[t[1]][s] # 0)

TypeOK ==
    /\ nreg \in 1..NP /\ dnreg \in 1..NP
    /\ w.pc \in {"idle", "sync", "hdr", "hsync", "idx", "isync", "csync", "bsync", "xsync",
                 "tsync", "orb", "psync", "lsync", "down", "refused", "closed"}
    /\ \A r \in Readers : rres[r] \in {"-", "ok", "evicted", "corrupt"}

(* An open, a refresh or a read returns a view, the item's bytes or       *)
(* Evicted, never Corrupt: the model has no damage.                        *)
NoCorrupt == \A r \in Readers : rres[r] # "corrupt"

(* Every view a reader took was the file's log at some instant of the     *)
(* operation; a synced view, a prefix of it with every commit synced.     *)
(* ("behind", from Probe5's refreshes, is ViewsCurrent's, not this one's: *)
(* a view the file held during the refresh but left before it began.)     *)
ViewsSound == \A r \in Readers : rbad[r] \ {"behind", "revived"} = {}

(* Parts (§R3.1): an open or refresh never presents an item that was     *)
(* dropped, or an old location of one that was moved, because a part      *)
(* still holds it: the catalog a view presents is the one the writer meant *)
(* each Index in its log to state, with the log applied.  ViewsSound      *)
(* leaves this out: the view is still a log the file had.                  *)
NoRevived == \A r \in Readers : "revived" \notin rbad[r]

(* The draft's own claim for refresh (§R8.2, Choice 5): once the writer   *)
(* has written the header that excludes a record, no later operation      *)
(* presents it.  Weaker than ViewsSound: a refresh may lag a region change.*)
ViewsNoExcluded == \A r \in Readers : "excluded" \notin rbad[r]

(* Round 5's other half of that claim: no refresh presents a view older   *)
(* than a head whose header was synced before the refresh began.  The     *)
(* draft claims more, heads synced before the probe (step 3) began; the   *)
(* model takes the durable heads at the refresh's start (StartOp), so a   *)
(* head synced during steps 1 and 2 is not checked.                       *)
ViewsCurrent == \A r \in Readers : "behind" \notin rbad[r]

(* A writer can always open the file again, and finds every acknowledged *)
(* commit's effect.                                                        *)
WriterReopens == ~g.refused
Durable == ~g.durBad

(* No region a durable catalog names is punched or reused. *)
PunchSafe == ~g.punchBad

(* An open or refresh of a file nothing changed during it returns a view. *)
QuietOpen == \A r \in Readers :
                (rd[r].pc = "idle" /\ rd[r].op \in {"open", "refresh"} /\ ~rchg[r])
                    => rres[r] = "ok"

(* New: a blob read returns the item's bytes or Evicted, across reuse     *)
(* (BHdr returns "ok" only when the bytes read were the item's).          *)
(* BlobQuiet: Evicted only when the item's region's header changed since  *)
(* the open read the header vector.  Not for a synced view: it can name   *)
(* an item that an acknowledged commit it leaves out (one nothing follows  *)
(* yet) dropped, whose region is already free, and Evicted is then the     *)
(* answer (§R10: a subscriber behind meets items gone to retention).       *)
BlobSound == \A r \in Readers :
                (rd[r].pc = "idle" /\ rd[r].op = "read") => rres[r] \in {"ok", "evicted"}
BlobQuiet == \A r \in Readers \ Pub : ~rbq[r]

(* FEval's left (above) reads only the view's last record and what step  *)
(* 2 found.  When a refresh presents with a cut, no commit with operations *)
(* under the view's header lies at or past the cut, up to the view's last *)
(* record: the view holds no commit that a later head excluded.            *)
NoHidden == \A r \in Readers :
              (rd[r].pc = "f_pres" /\ rd[r].cut # 0)
                => ~\E id \in 1..(nextR - 1) :
                       /\ rec[id].h = view[r].bh /\ rec[id].kind \in Ops
                       /\ rec[id].k >= rd[r].cut /\ rec[id].k <= rec[view[r].lastId].k

OpsEnd == \A r \in Readers : (rd[r].pc # "idle") ~> (rd[r].pc = "idle")

=============================================================================
