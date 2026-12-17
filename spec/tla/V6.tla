-------------------------------- MODULE V6 --------------------------------
(***************************************************************************)
(* The v6 single-file log (docs/FORMAT-v6.md): one writer process and     *)
(* reader processes sharing one file, at the level of cells and records.   *)
(*                                                                         *)
(* A cell stands for a run of bytes the size of a small record (or a       *)
(* filesystem block).  A record occupies 1 cell (head, meta and tail in    *)
(* one) or 3 cells (head and meta, body, tail).  A cell holds Zero or      *)
(* <<id, part>>: part `part` of record `id`.  Record ids are unique per    *)
(* write, so two records written at one offset with one number differ, as  *)
(* their CRCs would.  `rec[id]` holds what the record's bytes say.         *)
(*                                                                         *)
(* Variant "zeros" keeps zeros after the log, with punch_held,           *)
(* written_after and tail cleanup at close and open. It starts at        *)
(* 4fb9615, with close's full-volume fallback updated to 1532d0a.         *)
(* "pre-zeros" predates that design (ef65025), and is                     *)
(* now superseded code.  The Mut* constants                                *)
(* remove one rule each, to show the model is not vacuous.                 *)
(*                                                                         *)
(* README.md in this directory says what is abstracted away.              *)
(***************************************************************************)
EXTENDS Naturals, Integers, Sequences, FiniteSets, TLC

CONSTANTS
    Variant,          \* "pre-zeros" or "zeros"
    N,                \* cells the file may span
    MaxId,            \* record ids, header and first index included
    Chunk,            \* zeros: EXTEND_CHUNK, in cells
    Salts,            \* zeros: offsets a writing handle may draw
    DistinctSalts,    \* zeros: a new handle draws an offset other than the last one
    Readers,          \* reader processes
    Pub,              \* readers that keep the synced view (publishers), a subset
    MaxOps,           \* reader operations after the first open
    MaxCrash,         \* kills plus power losses
    MaxOpens,         \* writer opens after create
    PowerLoss,        \* a crash may lose unsynced cells and length changes
    SyncFail,         \* a sync may fail (EIO)
    TruncFail,        \* a truncate may fail
    ExtendFail,       \* zeros: a write of zeros may fail (a full volume)
    Markers,          \* the writer appends sync markers (a Writer, not ArchiveMut)
    MutNoPunchHeld,   \* mutation: punch without waiting for the length to move
    MutNoCloseZero,   \* mutation: close skips zeroing after failed truncates
    MutNoStep6,       \* mutation: §4.2 step 6 never restarts
    MutNoNumberCheck, \* mutation: written_after takes a record of any number
    MutNoDamLen,      \* mutation: a restart on a record that does not check names it
                      \* without reading the length again (the code before finding 7's fix)
    FixSecondIndex,   \* in neither branch: a second Index in the chain restarts the
                      \* attempt instead of failing it, counted as an attempt during
                      \* which the file changed (finding 1's candidate fix; counted as
                      \* changed from 2026-12-17, since with KeepLen a restart alone
                      \* ends in Corrupt at the restart limit)
    FixCapped,        \* in neither branch: a capped open's error is Evicted, not
                      \* Corrupt (finding 3's candidate fix)
    FixNoIndexError,  \* in neither branch: "no record leads back to an index" stands
                      \* only on an unchanged length, like the search bound's error
                      \* (finding 2's candidate fix)
    FixLenRepeat,     \* an oracle, not a fix: a reader can tell a length that went
                      \* down and came back from an unchanged one (finding 4)
    FixLostMarker,    \* §2.4's lost-marker rule (finding 5's fix, in the code): the
                      \* forward reads step over a lost sync marker
    KeepLen,          \* zeros, in the code: within a writing handle's life the length
                      \* never decreases; a failed append's cleanup and the close
                      \* zero the bytes after the log instead of truncating them
    OpenKeepLen       \* zeros, in neither branch: the writer's open also zeros the
                      \* bytes after the log instead of truncating them (finding 4 (d))

ASSUME Variant \in {"pre-zeros", "zeros"}
ASSUME Pub \subseteq Readers

Zero == <<0, 0>>
HdrEnd == 1          \* the header occupies cell 0
RESTARTS == 3
CHANGED == -2        \* the `last` of a changed attempt (u64::MAX - 1 in log.rs)
SHORTL == -1         \* the `last` of a short read (u64::MAX in log.rs)
Cells == 0..N-1
Ids == 1..MaxId

Max(a, b) == IF a > b THEN a ELSE b
Min(S) == CHOOSE x \in S : \A y \in S : x <= y
RoundUp(x) == ((x + Chunk - 1) \div Chunk) * Chunk

NullRec == [num |-> 0, kind |-> "-", idx |-> 0, len |-> 1, item |-> FALSE,
            kills |-> {}, live |-> {}, off |-> 0]

VARIABLES
    \* The file: what a read sees now, and what survives a power loss.
    cells, len, dcells, dlen,
    rec, nextId,
    syncedIds,        \* ids a successful sync covered
    \* The writer.
    wpc, wop, wcur, wpos, wat, wlen0,
    wend, wnum, widx, wdidx, wdidxId, wcat, wknown,
    wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt, widxEnds,
    \* Ghosts for the invariants.
    expect, unsure, refused, durBad, punchBad, crashes, opens,
    \* Readers.
    rpc, rop, rsub, rcap, view, A, O, rx, rres, rsave,
    rseen, rchg, rbad, rops

fileVars == <<cells, len, dcells, dlen>>
wVars == <<wpc, wop, wcur, wpos, wat, wlen0, wend, wnum, widx, wdidx, wdidxId,
           wcat, wknown, wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt,
           widxEnds>>
gVars == <<expect, unsure, refused, durBad, punchBad, crashes, opens>>
rVars == <<rpc, rop, rsub, rcap, view, A, O, rx, rres, rsave, rseen, rchg, rbad, rops>>
vars == <<fileVars, rec, nextId, syncedIds, wVars, gVars, rVars>>

(* Safety-check view: without power loss, durable snapshots are only     *)
(* replaced or preserved, never used to compute another next-state field.*)
(* Only TypeOK tests dlen, for the bound predicate kept below.            *)
(* Keep that predicate and all other variables, including syncedIds.     *)
(* When power loss is enabled, retain the complete state.                 *)
NoPowerView == IF PowerLoss THEN vars
               ELSE <<cells, len, (dlen \in 0..N), rec, nextId, syncedIds,
                      wVars, gVars, rVars>>

(* After the last permitted handle stops, every WriterStep is disabled   *)
(* (PowerLoss is false when this view is used). Reader steps preserve the *)
(* writer and never read its internals. Keep wpc/wend for the invariants. *)
StoppedWriterView == IF opens >= MaxOpens /\ wpc \in {"down", "closed", "refused"}
                     THEN <<wpc, wend>> ELSE wVars
NoPowerStoppedView == IF PowerLoss THEN vars
                      ELSE <<cells, len, (dlen \in 0..N), rec, nextId, syncedIds,
                             StoppedWriterView, gVars, rVars>>

-----------------------------------------------------------------------------
(* Frames.  A frame is a record with st \in {"unk", "none", "short", "ok"}. *)

FR(st) == [st |-> st, off |-> 0, end |-> 0, num |-> 0, kind |-> "-", idx |-> 0, id |-> 0]
NoFrame == FR("none")
ShortFrame == FR("short")
UnkFrame == FR("unk")

InfoOf(id, o) == [st |-> "ok", off |-> o, end |-> o + rec[id].len, num |-> rec[id].num,
                  kind |-> rec[id].kind, idx |-> rec[id].idx, id |-> id]

IsHead(v) == v[1] # 0 /\ v[2] = 0
IsTail(v) == v[1] # 0 /\ v[2] = rec[v[1]].len - 1

(* read_frame then verify (record.rs): the record at `o` within `lim`, the  *)
(* length the attempt read, from cells `c`, while the file's length is      *)
(* `cur`.  A read at or past `cur` meets the end of the file.               *)
FrameRead(c, cur, lim, o) ==
    IF o < HdrEnd \/ o >= lim \/ o >= N THEN NoFrame
    ELSE IF o >= cur THEN ShortFrame
    ELSE LET v == c[o] IN
         IF ~IsHead(v) THEN NoFrame
         ELSE LET l == rec[v[1]].len IN
              IF o + l > lim THEN NoFrame
              ELSE IF o + l - 1 >= cur THEN ShortFrame
              ELSE IF c[o + l - 1] = <<v[1], l - 1>> THEN InfoOf(v[1], o)
              ELSE NoFrame

(* The body of a 3-cell commit (its blob) checks. *)
BlobOK(c, cur, i) ==
    rec[i.id].len = 1 \/ (i.off + 1 < cur /\ c[i.off + 1] = <<i.id, 1>>)

Anchor(i) == IF i.kind = "I" THEN i.off ELSE i.idx

-----------------------------------------------------------------------------
(* §4.2 steps 2 to 5 over a chunk `ch` (the backward search's read) and a   *)
(* cache of frames `fc` (log.rs `Search::frames`).  Returns                 *)
(*   [t |-> "need", o]    : the frame at o has not been read yet;          *)
(*   [t |-> "chain", nodes]: the forward read from the index;              *)
(*   [t |-> "restart", last, dam] or [t |-> "corrupt", key].               *)

(* §2.4, "A lost sync marker".  The span at `o`, after the record `p`,     *)
(* that does not check is a marker's length.  The code tells this by       *)
(* bytes: a marker is 64 bytes and a commit with an operation at least 72, *)
(* so a span of 64 bytes after a commit held a marker.  A cell does not    *)
(* carry a length that tells them apart, so the model reads it from the    *)
(* record table: the record the writer wrote at `o`, numbered one past     *)
(* `p`, is a marker.                                                       *)
MarkerSized(o, n) ==
    /\ \E id \in Ids : rec[id].off = o /\ rec[id].num = n /\ rec[id].kind = "M"
    /\ \A id \in Ids : (rec[id].off = o /\ rec[id].num = n) => rec[id].kind = "M"

(* The record after a lost marker following `p`, when frame `g` at `p.end` *)
(* does not check and frame `h` one cell on is a record numbered two past  *)
(* `p` that names `p`'s index, and `p` is a commit with an operation ("C"; *)
(* the model's commits all carry one).                                     *)
LostMarker(p, g, h) ==
    /\ FixLostMarker
    /\ p.kind = "C"
    /\ g.st = "none"
    /\ h.st = "ok" /\ h.num = p.num + 2 /\ h.idx = p.idx
    /\ MarkerSized(p.end, p.num + 1)

RECURSIVE RunFrom(_, _)
RunFrom(fc, nodes) ==
    LET p == nodes[Len(nodes)] IN
    IF p.end >= N THEN [t |-> "run", nodes |-> nodes]
    ELSE IF fc[p.end].st = "unk" THEN [t |-> "need", o |-> p.end]
    ELSE IF fc[p.end].st = "ok" /\ fc[p.end].num = p.num + 1
    THEN RunFrom(fc, Append(nodes, fc[p.end]))
    ELSE IF ~FixLostMarker \/ p.kind # "C" \/ fc[p.end].st # "none" \/ p.end + 1 >= N
    THEN [t |-> "run", nodes |-> nodes]
    ELSE IF fc[p.end + 1].st = "unk" THEN [t |-> "need", o |-> p.end + 1]
    ELSE IF LostMarker(p, fc[p.end], fc[p.end + 1])
    THEN RunFrom(fc, Append(nodes, fc[p.end + 1]))
    ELSE [t |-> "run", nodes |-> nodes]

Finish(nodes, a, failed) ==
    LET last == nodes[Len(nodes)]
        later == {k \in 1..Len(failed) :
                    LET f == failed[k] IN
                    /\ f.off >= last.end
                    /\ f.num > last.num + 1
                    /\ \/ Anchor(f) = a
                       \/ (last.end <= Anchor(f) /\ Anchor(f) <= f.off)}
    IN IF later # {}
       THEN [t |-> "restart", last |-> failed[Min(later)].off, dam |-> last.end]
       ELSE [t |-> "chain", nodes |-> nodes]

RECURSIVE Search(_, _, _, _, _), Process(_, _, _, _, _)
Search(ch, fc, lim, e, failed) ==
    IF e <= HdrEnd
    THEN IF failed # <<>>
         THEN [t |-> "restart", last |-> failed[1].off, dam |-> -1]
         ELSE [t |-> "corrupt", key |-> <<"noindex", 0>>]
    ELSE LET w == ch[e - 1] IN
         IF IsTail(w) /\ e - rec[w[1]].len >= HdrEnd
         THEN LET s == e - rec[w[1]].len IN
              IF fc[s].st = "unk" THEN [t |-> "need", o |-> s]
              ELSE IF fc[s].st = "ok" /\ fc[s].end = e
                   THEN Process(ch, fc, lim, fc[s], failed)
                   ELSE Search(ch, fc, lim, e - 1, failed)
         ELSE Search(ch, fc, lim, e - 1, failed)

Process(ch, fc, lim, cand, failed) ==
    LET a == Anchor(cand) IN
    IF a < HdrEnd \/ a > cand.off \/ (cand.kind # "I" /\ a = cand.off)
    THEN Search(ch, fc, lim, cand.end - 1, failed)
    ELSE IF fc[a].st = "unk" THEN [t |-> "need", o |-> a]
    ELSE IF fc[a].st # "ok" \/ fc[a].kind # "I" \/ fc[a].idx # a
    THEN Search(ch, fc, lim, cand.end - 1, Append(failed, cand))
    ELSE LET run == RunFrom(fc, <<fc[a]>>) IN
         IF run.t = "need" THEN run
         ELSE LET nodes == run.nodes
                  ks == {k \in 1..Len(nodes) : nodes[k].end > cand.off}
              IN IF ks = {}
                 THEN Search(ch, fc, lim, cand.end - 1, Append(failed, cand))
                 ELSE IF nodes[Min(ks)].off = cand.off
                      THEN Finish(nodes, a, failed)
                      ELSE Search(ch, fc, lim, cand.end - 1, failed)

Core(ch, fc, lim) == Search(ch, fc, lim, lim, <<>>)

-----------------------------------------------------------------------------
(* log.rs `build`: frame every record of the chain again (fresh reads),     *)
(* check the final commit's blob, frame every record the index lists in    *)
(* LiveRecords, and apply the commits after the index.                     *)
(*                                                                         *)
(* A chain record framed again must match the walk's frame in number,      *)
(* kind, end and index offset (log.rs compares `Info`).  The walk framed   *)
(* it in this attempt at the same length, so one that differs or no longer *)
(* checks means the writer changed the bytes: the attempt is a changed one *)
(* (log.rs `Attempt::Changed`), which names no damaged record and which    *)
(* the restart limit reports as Evicted.  A record LiveRecords lists that  *)
(* does not check is named.                                                *)

SameFrame(f, g) == f.st = "ok" /\ f.num = g.num /\ f.kind = g.kind /\ f.end = g.end
                   /\ f.idx = g.idx

ApplyOne(cat, i) ==
    IF i.kind = "C"
    THEN (cat \cup (IF rec[i.id].item THEN {i.id} ELSE {})) \ rec[i.id].kills
    ELSE cat

RECURSIVE CatFold(_, _, _, _)
CatFold(fr, k, m, cat) == IF k > m THEN cat ELSE CatFold(fr, k + 1, m, ApplyOne(cat, fr[k]))

Build(c, cur, lim, nodes) ==
    LET n == Len(nodes)
        fr == TLCEval([k \in 1..n |-> FrameRead(c, cur, lim, nodes[k].off)])
        badk == {k \in 1..n : ~SameFrame(fr[k], nodes[k])}
    IN IF badk # {}
       THEN IF fr[Min(badk)].st = "short" THEN [t |-> "short"]
            ELSE [t |-> "changed"]
       ELSE
         LET last == fr[n]
             blobShort == n > 1 /\ last.kind = "C" /\ rec[last.id].len = 3 /\ last.off + 1 >= cur
             drop == n > 1 /\ last.kind = "C" /\ ~BlobOK(c, cur, last)
             m == IF drop THEN n - 1 ELSE n
             lr == rec[fr[1].id].live
             lrFr == TLCEval([x \in lr |-> FrameRead(c, cur, lim, rec[x].off)])
             lrBad == {x \in lr : lrFr[x].st # "ok"}
             second == {k \in 2..m : fr[k].kind \in {"I", "H"}}
         IN IF blobShort THEN [t |-> "short"]
            ELSE IF lrBad # {}
            THEN LET x == CHOOSE x \in lrBad : \A y \in lrBad : rec[x].off <= rec[y].off IN
                 IF lrFr[x].st = "short" THEN [t |-> "short"]
                 ELSE [t |-> "restart", last |-> nodes[n].off, dam |-> rec[x].off]
            ELSE IF second # {}
            THEN IF FixSecondIndex
                 THEN [t |-> "changed"]
                 ELSE [t |-> "corrupt", key |-> <<"second", fr[Min(second)].off>>]
            ELSE [t |-> "opened", end |-> fr[m].end, lastId |-> fr[m].id,
                  lastNum |-> fr[m].num, lastKind |-> fr[m].kind,
                  cat |-> CatFold(fr, 2, m, rec[fr[1].id].live),
                  idx |-> fr[1].off, idxId |-> fr[1].id,
                  clEnd |-> last.end, clNum |-> last.num, L |-> lim]

(* An open of a file nothing changes (the writer's open, which holds the    *)
(* lock, and the ground truth for readers).  Restarting on an unchanged     *)
(* file finds the same thing each time, so a restart ends in Corrupt.       *)
FullFC(c, l) == TLCEval([o \in Cells |-> FrameRead(c, l, l, o)])
StaticOpen(c, l) ==
    LET fc == FullFC(c, l)
        core == TLCEval(Core(c, fc, l)) IN
    IF core.t = "chain"
    THEN LET b == Build(c, l, l, core.nodes) IN
         IF b.t = "opened" THEN b ELSE [t |-> "corrupt"]
    ELSE [t |-> "corrupt"]

(* The file's log now: what an open of the file, frozen at this instant,    *)
(* returns.  Empty when that open fails.                                    *)
StaticOpenLog(c, l) == LET s == TLCEval(StaticOpen(c, l)) IN
                       IF s.t = "opened" THEN {<<s.end, s.lastId>>} ELSE {}
CurLog == StaticOpenLog(cells, len)

-----------------------------------------------------------------------------
(* Writer helpers. *)

Cut(c, e) == [i \in Cells |-> IF i >= e THEN Zero ELSE c[i]]
IdsIn(c) == {c[i][1] : i \in Cells} \ {0}
Extends == Variant = "zeros"
(* writer.rs truncate_tail on a handle that extends ahead: zero the bytes  *)
(* after the log and keep the length (zero_allocated).  The zero write can *)
(* fail like the truncate it replaces (EIO), or part way on a full volume. *)
Keeps == Extends /\ KeepLen
ZeroFail == TruncFail \/ ExtendFail

Dead(o, id) == o >= HdrEnd /\ o < wdidx /\ id \notin rec[wdidxId].live
HasDead == \E k \in wknown : Dead(k[1], k[2])

ExtTarget(need, l0) == Max(RoundUp(need) + wsalt, Max(wmax, l0) + 1)

(* Room in the model's file for an append of l cells and its zeros. *)
Room(l) == IF Extends THEN ExtTarget(wend + l, Max(len, wend + l)) <= N
                      ELSE wend + l <= N

(* `expect`: the catalog the writer's open found, with every acknowledged *)
(* commit since applied.  `unsure`: items a commit touched whose bytes were *)
(* written but whose sync did not return (it may survive or not, §2.4).    *)
DurOK(cat) == /\ (expect \ unsure) \subseteq cat
              /\ (cat \ expect) \subseteq unsure

ReaderBusy(r) == rpc[r] \notin {"idle", "done"}

(* Ghosts that every change to the file updates: the logs the file had      *)
(* during each reader's operation, and whether the file changed.           *)
(* rchg[r].any: the file changed during the reader's operation.           *)
(* rchg[r].shrunk: the length went down since the attempt's length read;   *)
(* FixLenRepeat lets the reader see it (an oracle for finding 4).          *)
NoChg == [any |-> FALSE, shrunk |-> FALSE]

Observe ==
    LET cl == IF \E r \in Readers : ReaderBusy(r)
              THEN TLCEval(StaticOpenLog(cells', len')) ELSE {}
    IN
    /\ rseen' = [r \in Readers |-> IF ReaderBusy(r) THEN rseen[r] \cup cl ELSE rseen[r]]
    /\ rchg' = [r \in Readers |->
                [any |-> rchg[r].any \/ (ReaderBusy(r) /\ (cells' # cells \/ len' # len)),
                 shrunk |-> rchg[r].shrunk \/ (ReaderBusy(r) /\ len' < len)]]

SyncOK == /\ dcells' = cells /\ dlen' = len
          /\ syncedIds' = syncedIds \cup IdsIn(cells)

NoView == [ok |-> FALSE, end |-> 0, lastId |-> 0, lastNum |-> 0, lastKind |-> "-",
           cat |-> {}, olen |-> 0]
NoOpened == [t |-> "-", end |-> 0, lastId |-> 0, lastNum |-> 0, lastKind |-> "-",
             cat |-> {}, idx |-> 0, idxId |-> 0, clEnd |-> 0, clNum |-> 0, L |-> 0]
NoA == [L |-> 0, ch |-> [i \in Cells |-> Zero], fc |-> [i \in Cells |-> UnkFrame],
        nodes |-> <<>>, op |-> NoOpened, now |-> 0, lastErr |-> <<"-", 0>>,
        rlast |-> 0, rdam |-> -1]
NoO == [seen |-> <<>>, prevErr |-> <<"-", 0>>, prevDam |-> <<-1, -1, -1>>]

-----------------------------------------------------------------------------
Init ==
    /\ cells = [i \in Cells |-> IF i = 0 THEN <<1, 0>> ELSE IF i = 1 THEN <<2, 0>> ELSE Zero]
    /\ len = 2
    /\ dcells = cells /\ dlen = 2
    /\ rec = [id \in Ids |-> IF id = 1 THEN [NullRec EXCEPT !.kind = "H"]
                             ELSE IF id = 2 THEN [NullRec EXCEPT !.num = 1, !.kind = "I",
                                                   !.idx = 1, !.off = 1]
                             ELSE NullRec]
    /\ nextId = 3
    /\ syncedIds = {1, 2}
    /\ wpc = "idle" /\ wop = "-" /\ wcur = 0 /\ wpos = 0 /\ wat = 0 /\ wlen0 = 0
    /\ wend = 2 /\ wnum = 1 /\ widx = 1 /\ wdidx = 1 /\ wdidxId = 2
    /\ wcat = {} /\ wknown = {<<1, 2>>}
    /\ wtorn = FALSE /\ wheld = FALSE /\ wmax = 2
    /\ wsalt \in Salts /\ wlastSalt = 0 /\ wmark = FALSE
    /\ wclosedAt = -1 /\ widxEnds = 2
    /\ expect = {} /\ unsure = {} /\ refused = FALSE /\ durBad = FALSE
    /\ punchBad = FALSE /\ crashes = 0 /\ opens = 0
    /\ rpc = [r \in Readers |-> "idle"]
    /\ rop = [r \in Readers |-> "-"]
    /\ rsub = [r \in Readers |-> "-"]
    /\ rcap = [r \in Readers |-> -1]
    /\ view = [r \in Readers |-> NoView]
    /\ A = [r \in Readers |-> NoA]
    /\ O = [r \in Readers |-> NoO]
    /\ rx = [r \in Readers |-> 0]
    /\ rres = [r \in Readers |-> "-"]
    /\ rsave = [r \in Readers |-> 0]
    /\ rseen = [r \in Readers |-> {}]
    /\ rchg = [r \in Readers |-> NoChg]
    /\ rbad = [r \in Readers |-> "-"]
    /\ rops = [r \in Readers |-> MaxOps]

-----------------------------------------------------------------------------
(* The writer. *)

UnchangedReaders == UNCHANGED <<rpc, rop, rsub, rcap, view, A, O, rx, rres, rsave, rbad, rops>>

(* Start an append of a record with fields `r` (§2.4: one pwrite at the end *)
(* of the log).  A torn tail left by a failed append is truncated first.   *)
StartAppend(op, r) ==
    /\ nextId <= MaxId
    /\ Room(r.len)
    /\ rec' = [rec EXCEPT ![nextId] = r]
    /\ nextId' = nextId + 1
    /\ wcur' = nextId /\ wop' = op /\ wpos' = 0 /\ wat' = wend
    /\ wlen0' = len
    /\ wpc' = IF wtorn THEN "trunc" ELSE "write"

NewRec(kind, l, item, kills, live) ==
    [num |-> wnum + 1, kind |-> kind, idx |-> IF kind = "I" THEN wend ELSE widx,
     len |-> l, item |-> item, kills |-> kills, live |-> live, off |-> wend]

CommitAdd(l) ==
    /\ wpc = "idle"
    /\ StartAppend("commit", NewRec("C", l, TRUE, {}, {}))
    /\ UNCHANGED <<fileVars, syncedIds, wend, wnum, widx, wdidx, wdidxId, wcat, wknown,
                   wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt, widxEnds, gVars,
                   rseen, rchg>>
    /\ UnchangedReaders

CommitKill(x) ==
    /\ wpc = "idle"
    /\ StartAppend("commit", NewRec("C", 1, FALSE, {x}, {}))
    /\ UNCHANGED <<fileVars, syncedIds, wend, wnum, widx, wdidx, wdidxId, wcat, wknown,
                   wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt, widxEnds, gVars,
                   rseen, rchg>>
    /\ UnchangedReaders

WriteIndex ==
    /\ wpc = "idle"
    /\ widxEnds # wend
    /\ StartAppend("index", NewRec("I", 1, FALSE, {}, wcat))
    /\ UNCHANGED <<fileVars, syncedIds, wend, wnum, widx, wdidx, wdidxId, wcat, wknown,
                   wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt, widxEnds, gVars,
                   rseen, rchg>>
    /\ UnchangedReaders

(* §4.4: close writes an Index unless the log ends with one, then Closed,   *)
(* then removes the tail, with the zeros design's full-volume fallback.    *)
Close ==
    /\ wpc = "idle"
    /\ IF wclosedAt = wend
       THEN /\ wpc' = "ctrunc"
            /\ UNCHANGED <<rec, nextId, wcur, wop, wpos, wat, wlen0>>
       ELSE IF widxEnds = wend
            THEN StartAppend("closed", NewRec("X", 1, FALSE, {}, {}))
            ELSE StartAppend("cindex", NewRec("I", 1, FALSE, {}, wcat))
    /\ UNCHANGED <<fileVars, syncedIds, wend, wnum, widx, wdidx, wdidxId, wcat, wknown,
                   wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt, widxEnds, gVars,
                   rseen, rchg>>
    /\ UnchangedReaders

CloseRecord ==
    /\ wpc = "cclosed"
    /\ StartAppend("closed", NewRec("X", 1, FALSE, {}, {}))
    /\ UNCHANGED <<fileVars, syncedIds, wend, wnum, widx, wdidx, wdidxId, wcat, wknown,
                   wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt, widxEnds, gVars,
                   rseen, rchg>>
    /\ UnchangedReaders

(* The pc to return to when an append fails: a close that fails drops the *)
(* handle.                                                                  *)
FailPc == IF wop \in {"cindex", "closed"} THEN "down" ELSE "idle"

(* writer.rs truncate_tail: stat, record the length in max_len, truncate, *)
(* sync.  A failed stat skips the rest and leaves max_len.                 *)
TailMax == IF Extends THEN Max(wmax, len) ELSE wmax

(* truncate_tail before an append. *)
Trunc ==
    /\ wpc = "trunc"
    /\ \/ /\ (IF Keeps THEN ZeroFail ELSE TruncFail)
          /\ wpc' = FailPc
          /\ wmax' \in {wmax, TailMax}
          /\ UNCHANGED <<fileVars, syncedIds, wtorn, wlen0>>
       \/ /\ cells' = Cut(cells, wend) /\ len' = (IF Keeps THEN len ELSE wend)
          /\ wmax' = TailMax
          /\ \/ /\ dcells' = cells' /\ dlen' = wend
                /\ syncedIds' = syncedIds \cup IdsIn(cells')
                /\ wtorn' = FALSE /\ wpc' = "write" /\ wlen0' = len'
             \/ /\ SyncFail
                /\ UNCHANGED <<dcells, dlen, syncedIds, wtorn, wlen0>>
                /\ wpc' = FailPc
    /\ UNCHANGED <<rec, nextId, wop, wcur, wpos, wat, wend, wnum, widx, wdidx, wdidxId,
                   wcat, wknown, wheld, wsalt, wlastSalt, wmark, wclosedAt,
                   widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

(* One cell of the record's pwrite.  A reader may see any prefix (§2.4). *)
Write ==
    /\ wpc = "write"
    /\ LET o == wat + wpos IN
       /\ cells' = [cells EXCEPT ![o] = <<wcur, wpos>>]
       /\ len' = Max(len, o + 1)
    /\ wpos' = wpos + 1
    /\ wpc' = IF wpos + 1 < rec[wcur].len THEN "write"
              ELSE IF Extends THEN "ext" ELSE "sync"
    \* append_moving sets punch_held once an index's bytes are written.
    /\ wheld' = IF wpos + 1 = rec[wcur].len /\ wop \in {"index", "cindex"} /\ Extends
                   /\ ~MutNoPunchHeld
                THEN TRUE ELSE wheld
    /\ unsure' = IF wpos + 1 = rec[wcur].len /\ wop = "commit"
                 THEN unsure \cup {wcur} \cup rec[wcur].kills ELSE unsure
    /\ UNCHANGED <<dcells, dlen, rec, nextId, syncedIds, wop, wcur, wat, wlen0, wend, wnum,
                   widx, wdidx, wdidxId, wcat, wknown, wtorn, wmax, wsalt, wlastSalt,
                   wmark, wclosedAt, widxEnds, expect, refused, durBad, punchBad, crashes,
                   opens>>
    /\ UnchangedReaders
    /\ Observe

(* zeros extend_past, after the record's write and before its sync.     *)
(* A record that crossed the length releases punch_held only when it ends *)
(* past every length the handle has had (max_len, writer.rs:1468).       *)
Ext ==
    /\ wpc = "ext"
    /\ LET need == wat + rec[wcur].len
           forced == wop \in {"index", "cindex"}
           crossed == need > wlen0
           m1 == Max(wmax, wlen0)
           m2 == IF crossed THEN Max(m1, need) ELSE m1
           target == Max(RoundUp(need) + wsalt, m2 + 1)
           held0 == IF crossed /\ need > m1 THEN FALSE ELSE wheld
       IN IF ~crossed /\ ~forced
          THEN /\ UNCHANGED <<len, wmax, wheld>>
               /\ cells' = cells
          ELSE \/ /\ len' = Max(len, target) /\ wmax' = target /\ wheld' = FALSE
                  /\ cells' = cells
               \/ /\ ExtendFail
                  /\ cells' = cells
                  /\ \/ /\ held0          \* the grow (or the punch of zeros, then the grow) moves it
                        /\ len' = Max(len, target) /\ wmax' = target /\ wheld' = FALSE
                     \/ /\ len' \in {len} \cup {l \in (Max(need, wlen0) + 1)..(target - 1) : l > len}
                        /\ wmax' = Max(m2, len') /\ wheld' = held0
    /\ wpc' = "sync"
    /\ UNCHANGED <<dcells, dlen, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0, wend,
                   wnum, widx, wdidx, wdidxId, wcat, wknown, wtorn, wsalt, wlastSalt, wmark,
                   wclosedAt, widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

(* The record's sync returns. *)
SyncDone ==
    /\ wpc = "sync"
    /\ SyncOK
    /\ LET e == wat + rec[wcur].len IN
       /\ wend' = e /\ wnum' = wnum + 1
       /\ wknown' = wknown \cup {<<wat, wcur>>}
       /\ CASE wop = "commit" ->
                 /\ wcat' = ApplyOne(wcat, InfoOf(wcur, wat))
                 /\ expect' = ApplyOne(expect, InfoOf(wcur, wat))
                 /\ unsure' = unsure \ ({wcur} \cup rec[wcur].kills)
                 /\ wmark' = TRUE
                 /\ wpc' = "idle"
                 /\ UNCHANGED <<widx, wdidx, wdidxId, widxEnds>>
            [] wop \in {"index", "cindex"} ->
                 /\ widx' = wat /\ wdidx' = wat /\ wdidxId' = wcur
                 /\ widxEnds' = e /\ wmark' = FALSE
                 /\ wpc' = IF wop = "cindex" THEN "cclosed" ELSE "idle"
                 /\ UNCHANGED <<wcat, expect, unsure>>
            [] wop = "closed" ->
                 /\ wmark' = FALSE /\ wpc' = "ctrunc"
                 /\ UNCHANGED <<wcat, expect, unsure, widx, wdidx, wdidxId, widxEnds>>
    /\ UNCHANGED <<cells, len, rec, nextId, wop, wcur, wpos, wat, wlen0, wtorn, wheld,
                   wmax, wsalt, wlastSalt, wclosedAt, refused, durBad, punchBad,
                   crashes, opens, rseen, rchg>>
    /\ UnchangedReaders

(* The record's sync fails (EIO).  The writer reports the append as failed *)
(* and truncates the record away, which may fail too; the next append      *)
(* retries the truncate (§2.4).                                            *)
SyncFailed ==
    /\ wpc = "sync"
    /\ SyncFail
    /\ unsure' = unsure \cup (IF wop = "commit" THEN {wcur} \cup rec[wcur].kills ELSE {})
    /\ \/ /\ (IF Keeps THEN ZeroFail ELSE TruncFail)
          /\ wtorn' = TRUE
          /\ wmax' \in {wmax, TailMax}
          /\ UNCHANGED <<cells, len, dcells, dlen, syncedIds>>
       \/ /\ cells' = Cut(cells, wat) /\ len' = (IF Keeps THEN len ELSE wat)
          /\ wmax' = TailMax
          /\ \/ /\ dcells' = cells' /\ dlen' = len'
                /\ syncedIds' = syncedIds \cup IdsIn(cells')
                /\ wtorn' = FALSE
             \/ /\ UNCHANGED <<dcells, dlen, syncedIds>>
                /\ wtorn' = TRUE
    /\ wpc' = FailPc
    /\ UNCHANGED <<rec, nextId, wop, wcur, wpos, wat, wlen0, wend, wnum, widx, wdidx,
                   wdidxId, wcat, wknown, wheld, wsalt, wlastSalt, wmark, wclosedAt,
                   widxEnds, expect, refused, durBad, punchBad, crashes, opens>>
    /\ UnchangedReaders
    /\ Observe

(* §2.4: a sync marker, a commit with no operations, written after a      *)
(* commit's sync returned and with no sync of its own.  writer.rs          *)
(* mark_synced writes it with write_at: no zeros follow it.                *)
Marker ==
    /\ wpc = "idle" /\ Markers /\ wmark /\ ~wtorn
    /\ nextId <= MaxId /\ Room(1)
    /\ rec' = [rec EXCEPT ![nextId] = NewRec("M", 1, FALSE, {}, {})]
    /\ wcur' = nextId /\ nextId' = nextId + 1
    /\ wpc' = "marker"
    /\ UNCHANGED <<fileVars, syncedIds, wop, wpos, wat, wlen0, wend, wnum, widx, wdidx,
                   wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt, wlastSalt, wmark,
                   wclosedAt, widxEnds, gVars, rseen, rchg>>
    /\ UnchangedReaders

(* The marker's write.  (Its record was allocated in the step before, so  *)
(* `Observe` reads the record table this step leaves unchanged.)          *)
MarkerWrite ==
    /\ wpc = "marker"
    /\ cells' = [cells EXCEPT ![wend] = <<wcur, 0>>]
    /\ len' = Max(len, wend + 1)
    /\ wknown' = wknown \cup {<<wend, wcur>>}
    /\ wend' = wend + 1 /\ wnum' = wnum + 1 /\ wmark' = FALSE
    /\ wpc' = "idle"
    /\ UNCHANGED <<dcells, dlen, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0, widx,
                   wdidx, wdidxId, wcat, wtorn, wheld, wmax, wsalt, wlastSalt, wclosedAt,
                   widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

(* §10.3: punch a dead record.  The partial blocks at a run's two ends     *)
(* stay allocated, so its first and last cell may survive.  zeros: not while *)
(* punch_held.                                                              *)
Punch(k, kh, kt) ==
    /\ wpc = "idle"
    /\ k \in wknown
    /\ Dead(k[1], k[2])
    /\ (~Extends \/ MutNoPunchHeld \/ ~wheld)
    /\ LET o == k[1]
           l == rec[k[2]].len
           lo == o + (IF kh THEN 1 ELSE 0)
           hi == o + l - (IF kt THEN 1 ELSE 0)
       IN /\ lo < hi
          /\ cells' = [i \in Cells |-> IF lo <= i /\ i < hi THEN Zero ELSE cells[i]]
    /\ wknown' = wknown \ {k}
    /\ punchBad' = (punchBad \/ (rec[k[2]].item /\ k[2] \in wcat))
    /\ UNCHANGED <<len, dcells, dlen, rec, nextId, syncedIds, wpc, wop, wcur, wpos, wat,
                   wlen0, wend, wnum, widx, wdidx, wdidxId, wcat, wtorn, wheld, wmax, wsalt,
                   wlastSalt, wmark, wclosedAt, widxEnds, expect, unsure, refused, durBad,
                   crashes, opens>>
    /\ UnchangedReaders
    /\ Observe

(* §4.4, §10.1, writer.rs truncate_tail / close_in_place at 1532d0a.       *)
(* A truncate is followed by a commit sync. On either failure, punch whole *)
(* blocks past the log and retry once; then zero allocated tail bytes and *)
(* commit-sync. Only then release preallocation (abstracted) and full-sync.*)
(* The superseded pre-zeros close keeps its truncate-then-full-sync path.*)
CloseTrunc ==
    /\ wpc \in {"ctrunc", "cretry"}
    /\ IF Keeps
       THEN /\ UNCHANGED <<cells, len>>
            /\ wpc' = IF len > wend THEN "czero" ELSE "csync"
       ELSE IF len > wend
       THEN \/ /\ cells' = Cut(cells, wend) /\ len' = wend
                  /\ wpc' = IF ~Extends THEN "csync"
                            ELSE IF wpc = "ctrunc" THEN "ctsync" ELSE "crsync"
            \/ /\ TruncFail /\ UNCHANGED <<cells, len>>
                  /\ wpc' = IF ~Extends THEN "down"
                            ELSE IF wpc = "ctrunc" THEN "cpunch" ELSE "czero"
       ELSE /\ UNCHANGED <<cells, len>>
            /\ wpc' = IF wpc = "ctrunc" THEN "csync" ELSE "crsync"
    /\ wmax' = IF wpc = "ctrunc" /\ len > wend /\ ~Keeps THEN TailMax ELSE wmax
    /\ UNCHANGED <<dcells, dlen, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0, wend,
                   wnum, widx, wdidx, wdidxId, wcat, wknown, wtorn, wheld, wsalt,
                   wlastSalt, wmark, wclosedAt, widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

CloseTailSync ==
    /\ wpc \in {"ctsync", "crsync", "czsync"}
    /\ \/ /\ SyncOK /\ wpc' = "csync"
       \/ /\ SyncFail /\ UNCHANGED <<dcells, dlen, syncedIds>>
             /\ wpc' = IF ~Extends \/ wpc = "czsync" THEN "down"
                       ELSE IF wpc = "ctsync" THEN "cpunch" ELSE "czero"
    /\ UNCHANGED <<cells, len, rec, nextId, wop, wcur, wpos, wat, wlen0, wend, wnum, widx,
                   wdidx, wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt, wlastSalt, wmark,
                   wclosedAt, widxEnds, gVars, rseen, rchg>>
    /\ UnchangedReaders

(* Like Punch, abstract the partial blocks at either end by allowing the *)
(* first/last cell to survive. No whole block, refusal or failure skips   *)
(* the retry and proceeds to zeroing. Punching never changes the length. *)
ClosePunch ==
    /\ wpc = "cpunch"
    /\ \/ /\ \E kh, kt \in BOOLEAN :
                  LET lo == wend + (IF kh THEN 1 ELSE 0)
                      hi == len - (IF kt THEN 1 ELSE 0)
                  IN /\ lo < hi
                     /\ cells' = [i \in Cells |-> IF lo <= i /\ i < hi THEN Zero ELSE cells[i]]
             /\ wpc' = "cretry"
       \/ /\ UNCHANGED cells /\ wpc' = "czero"
    /\ UNCHANGED <<len, dcells, dlen, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0,
                   wend, wnum, widx, wdidx, wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt,
                   wlastSalt, wmark, wclosedAt, widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

CloseZero ==
    /\ wpc = "czero"
    /\ \/ /\ cells' = (IF MutNoCloseZero THEN cells ELSE Cut(cells, wend))
             /\ wpc' = "czsync"
       \/ /\ (IF Keeps THEN ZeroFail ELSE ExtendFail)
             \* A failed zero write may have zeroed only a prefix; close fails.
             /\ \E to \in wend..len :
                   cells' = [i \in Cells |-> IF wend <= i /\ i < to THEN Zero ELSE cells[i]]
             /\ wpc' = "down"
    /\ UNCHANGED <<len, dcells, dlen, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0,
                   wend, wnum, widx, wdidx, wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt,
                   wlastSalt, wmark, wclosedAt, widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

CloseSync ==
    /\ wpc = "csync"
    /\ \/ SyncOK /\ wpc' = "closed"
       \/ SyncFail /\ UNCHANGED <<dcells, dlen, syncedIds>> /\ wpc' = "down"
    /\ UNCHANGED <<cells, len, rec, nextId, wop, wcur, wpos, wat, wlen0, wend, wnum, widx,
                   wdidx, wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt, wlastSalt, wmark,
                   wclosedAt, widxEnds, gVars, rseen, rchg>>
    /\ UnchangedReaders

(* A kill of the writer process: the page cache keeps every write. *)
Kill ==
    /\ wpc \notin {"down", "closed", "refused"}
    /\ crashes < MaxCrash
    /\ crashes' = crashes + 1
    /\ wpc' = "down"
    /\ UNCHANGED <<fileVars, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0, wend,
                   wnum, widx, wdidx, wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt,
                   wlastSalt, wmark, wclosedAt, widxEnds, expect, unsure, refused, durBad,
                   punchBad, opens, rseen, rchg>>
    /\ UnchangedReaders

(* A power loss: each cell written since the last sync keeps its new value *)
(* or its old one, block by block; an unsynced length change survives or   *)
(* not.  Every process dies, readers included.                             *)
Power ==
    /\ PowerLoss
    /\ wpc \notin {"refused"}
    /\ crashes < MaxCrash
    /\ \E S \in SUBSET {i \in Cells : cells[i] # dcells[i]}, nl \in {len, dlen} :
         LET c2 == [i \in Cells |-> IF i >= nl THEN Zero
                                    ELSE IF i \in S THEN cells[i] ELSE dcells[i]]
         IN /\ cells' = c2 /\ len' = nl /\ dcells' = c2 /\ dlen' = nl
    /\ crashes' = crashes + 1
    /\ wpc' = "down"
    /\ rpc' = [r \in Readers |-> "idle"]
    /\ view' = [r \in Readers |-> NoView]
    /\ A' = [r \in Readers |-> NoA]
    /\ O' = [r \in Readers |-> NoO]
    /\ rop' = [r \in Readers |-> "-"]
    /\ rsub' = [r \in Readers |-> "-"]
    /\ rcap' = [r \in Readers |-> -1]
    /\ rseen' = [r \in Readers |-> {}]
    /\ rchg' = [r \in Readers |-> NoChg]
    /\ UNCHANGED <<rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0, wend, wnum, widx,
                   wdidx, wdidxId, wcat, wknown, wtorn, wheld, wmax, wsalt, wlastSalt, wmark,
                   wclosedAt, widxEnds, expect, unsure, refused, durBad, punchBad, opens,
                   rx, rres, rsave, rbad, rops>>

(* §8.1: a writer opens the file: §4.2 on a file nothing changes, truncate *)
(* to the end of the log (pre-zeros: a torn tail; zeros: also the zeros), sync,   *)
(* rebuild the record table.  zeros: punch_held until the length moves; if   *)
(* there is something to punch it moves the length first.                  *)
Reopen ==
    /\ wpc \in {"down", "closed"}
    /\ opens < MaxOpens
    /\ opens' = opens + 1
    /\ LET s == StaticOpen(cells, len) IN
       IF s.t # "opened"
       THEN /\ wpc' = "refused" /\ refused' = TRUE
            /\ UNCHANGED <<fileVars, syncedIds, wend, wnum, widx, wdidx, wdidxId, wcat,
                           wknown, wtorn, wheld, wmax, wsalt, wlastSalt, wmark, wclosedAt,
                           widxEnds, durBad, expect, unsure>>
       ELSE LET E == s.end
                tr == len > E /\ ~(Extends /\ OpenKeepLen)
                c2 == IF len > E THEN Cut(cells, E) ELSE cells
            IN /\ cells' = c2 /\ len' = (IF tr THEN E ELSE len)
               /\ dcells' = c2 /\ dlen' = len'
               /\ syncedIds' = syncedIds \cup IdsIn(c2)
               /\ wend' = E /\ wnum' = s.lastNum /\ widx' = s.idx
               /\ wdidx' = s.idx /\ wdidxId' = s.idxId /\ wcat' = s.cat
               /\ wknown' = {<<o, c2[o][1]>> : o \in {o \in HdrEnd..(N - 1) :
                                 o < E /\ FrameRead(c2, E, E, o).st = "ok"}}
               /\ wtorn' = FALSE
               /\ wlastSalt' = wsalt
               /\ wsalt' \in (IF DistinctSalts THEN Salts \ {wsalt} ELSE Salts)
               /\ wmax' = len
               /\ wheld' = (Extends /\ ~tr /\ ~MutNoPunchHeld)
               /\ wmark' = (s.lastKind = "C")
               /\ wclosedAt' = IF s.lastKind = "X" THEN E ELSE -1
               /\ widxEnds' = IF s.lastKind = "I" THEN E ELSE -1
               /\ durBad' = (durBad \/ ~DurOK(s.cat))
               /\ expect' = s.cat /\ unsure' = {}
               /\ wpc' = "oext"
               /\ UNCHANGED refused
    /\ UNCHANGED <<rec, nextId, wop, wcur, wpos, wat, wlen0, punchBad, crashes>>
    /\ UnchangedReaders
    /\ Observe

(* zeros §8.1: an open with records to punch whose truncate did not move the *)
(* length moves it before punching (extend_past(end, len0, forced)).       *)
OpenExt ==
    /\ wpc = "oext"
    /\ IF Extends /\ wheld /\ HasDead
       THEN LET target == Max(RoundUp(wend) + wsalt, Max(wmax, len) + 1) IN
            IF target > N THEN UNCHANGED <<len, wmax, wheld>> ELSE
            \/ /\ len' = Max(len, target) /\ wmax' = target /\ wheld' = FALSE
               \/ /\ ExtendFail
                  /\ \/ len' = Max(len, target) /\ wmax' = target /\ wheld' = FALSE
                     \/ UNCHANGED <<len, wmax, wheld>>
       ELSE UNCHANGED <<len, wmax, wheld>>
    /\ wpc' = "idle"
    /\ UNCHANGED <<cells, dcells, dlen, rec, nextId, syncedIds, wop, wcur, wpos, wat, wlen0,
                   wend, wnum, widx, wdidx, wdidxId, wcat, wknown, wtorn, wsalt, wlastSalt,
                   wmark, wclosedAt, widxEnds, gVars>>
    /\ UnchangedReaders
    /\ Observe

-----------------------------------------------------------------------------
(* Readers. *)

OpenPhases == {"o_len", "o_chunk", "o_core", "o_build", "o_s6len", "o_s6head", "o_errlen",
               "o_damlen"}

Upd(f, r, v) == [f EXCEPT ![r] = v]

(* Start an open (log::open) for purpose `sub`: "view", "fresh" or "cut". *)
BeginOpen(r, sub, cap) ==
    /\ rsub' = Upd(rsub, r, sub)
    /\ rcap' = Upd(rcap, r, cap)
    /\ O' = Upd(O, r, NoO)
    /\ rpc' = Upd(rpc, r, "o_len")

(* What the length read returns: a capped open (§12.1, the synced view's   *)
(* open over the file cut at a held-back commit) always reads its cap.     *)
LenFor(r) == IF rcap[r] >= 0 /\ rcap[r] < len THEN rcap[r] ELSE len

(* The length read again equals the attempt's (and, with FixLenRepeat, did *)
(* not go down and come back in between).                                  *)
SameLen(r, now) == now = A[r].L /\ ~(FixLenRepeat /\ rchg[r].shrunk)

RUnch == UNCHANGED <<fileVars, rec, nextId, syncedIds, wVars, gVars>>

(* Step 2's length. *)
OLen(r) ==
    /\ rpc[r] = "o_len"
    /\ A' = Upd(A, r, [NoA EXCEPT !.L = LenFor(r), !.lastErr = O[r].prevErr])
    /\ O' = Upd(O, r, [O[r] EXCEPT !.prevErr = <<"-", 0>>])
    /\ rpc' = Upd(rpc, r, "o_chunk")
    /\ rchg' = Upd(rchg, r, [rchg[r] EXCEPT !.shrunk = FALSE])
    /\ RUnch
    /\ UNCHANGED <<rop, rsub, rcap, view, rx, rres, rsave, rseen, rbad, rops>>

-----------------------------------------------------------------------------
(* What an open's result does, by purpose. *)

(* §2.4, §12.1: a synced view leaves out a last commit with operations     *)
(* unless bytes follow it (zeros: a non-zero sync word; pre-zeros: a longer file) *)
(* and the record at its offset is still the one framed.                   *)
HeldBack(e, id) ==
    IF Variant = "zeros"
    THEN e >= len \/ e >= N \/ cells[e] = Zero \/ cells[e - 1] # <<id, rec[id].len - 1>>
    ELSE len <= e \/ cells[e - 1] # <<id, rec[id].len - 1>>

ViewOf(op, olen) == [ok |-> TRUE, end |-> op.end, lastId |-> op.lastId, lastNum |-> op.lastNum,
                     lastKind |-> op.lastKind, cat |-> op.cat, olen |-> olen]

(* Invariant 2's checks when a view is taken: the log was the file's log  *)
(* at some instant of the operation; a synced view holds no commit whose  *)
(* sync has not returned.                                                  *)
CheckView(r, v, synced) ==
    IF <<v.end, v.lastId>> \notin rseen[r] THEN "notlinear"
    ELSE IF synced /\ v.lastKind = "C" /\ v.lastId \notin syncedIds THEN "unsynced"
    ELSE rbad[r]

Done(r, res) ==
    CASE rsub[r] = "view" ->
           IF res.t # "opened"
           THEN /\ rres' = Upd(rres, r, res.t)
                /\ rpc' = Upd(rpc, r, "idle")
                /\ UNCHANGED <<view, rbad, rsub, rcap, rsave>>
                /\ UNCHANGED <<O, rop, rx, rseen, rchg, rops>>
           ELSE IF r \in Pub /\ res.lastKind = "C"
                THEN \* open_view(synced): frame the last commit again and test it
                     LET e == res.end
                         id == res.lastId
                         keep == e - 1 < len /\ cells[e - 1] = <<id, rec[id].len - 1>>
                                 /\ ~HeldBack(e, id)
                     IN IF keep
                        THEN /\ view' = Upd(view, r, ViewOf(res, res.L))
                             /\ rbad' = Upd(rbad, r, CheckView(r, ViewOf(res, res.L), TRUE))
                             /\ rres' = Upd(rres, r, "ok")
                             /\ rpc' = Upd(rpc, r, "idle")
                             /\ UNCHANGED <<rsub, rcap, rsave, O, rop, rx, rseen, rchg, rops>>
                        ELSE /\ rsave' = Upd(rsave, r, res.L)
                             /\ rsub' = Upd(rsub, r, "cut")
                             /\ rcap' = Upd(rcap, r, e - rec[id].len)
                             /\ O' = Upd(O, r, NoO)
                             /\ rpc' = Upd(rpc, r, "o_len")
                             /\ UNCHANGED <<view, rbad, rres, rop, rx, rseen, rchg, rops>>
                ELSE /\ view' = Upd(view, r, ViewOf(res, res.L))
                     /\ rbad' = Upd(rbad, r, CheckView(r, ViewOf(res, res.L), r \in Pub))
                     /\ rres' = Upd(rres, r, "ok")
                     /\ rpc' = Upd(rpc, r, "idle")
                     /\ UNCHANGED <<rsub, rcap, rsave, O, rop, rx, rseen, rchg, rops>>
      [] rsub[r] = "cut" ->
           IF res.t # "opened"
           THEN /\ rres' = Upd(rres, r, IF FixCapped /\ res.t = "corrupt" THEN "evicted" ELSE res.t)
                /\ rpc' = Upd(rpc, r, "idle")
                /\ rcap' = Upd(rcap, r, -1)
                /\ UNCHANGED <<view, rbad, rsub, rsave, O, rop, rx, rseen, rchg, rops>>
           ELSE \* a capped open's log is a prefix of the file's; only the synced rule applies
                LET v == ViewOf(res, rsave[r]) IN
                /\ view' = Upd(view, r, v)
                /\ rbad' = Upd(rbad, r, IF v.lastKind = "C" /\ v.lastId \notin syncedIds
                                        THEN "unsynced" ELSE rbad[r])
                /\ rres' = Upd(rres, r, "ok")
                /\ rpc' = Upd(rpc, r, "idle")
                /\ rcap' = Upd(rcap, r, -1)
                /\ UNCHANGED <<rsub, rsave, O, rop, rx, rseen, rchg, rops>>
      [] rsub[r] = "fresh" ->
           \* §12.3: the read's blob failed its CRC; a fresh open decides.
           IF res.t # "opened"
           THEN /\ rres' = Upd(rres, r, res.t)
                /\ rpc' = Upd(rpc, r, "idle")
                /\ UNCHANGED <<view, rbad, rsub, rcap, rsave, O, rop, rx, rseen, rchg, rops>>
           ELSE /\ rbad' = Upd(rbad, r, IF <<res.end, res.lastId>> \notin rseen[r]
                                        THEN "notlinear" ELSE rbad[r])
                /\ IF rx[r] \in res.cat
                   THEN /\ rpc' = Upd(rpc, r, "r_blob2")
                        /\ UNCHANGED rres
                   ELSE /\ rres' = Upd(rres, r, "evicted")
                        /\ rpc' = Upd(rpc, r, "idle")
                /\ UNCHANGED <<view, rsub, rcap, rsave, O, rop, rx, rseen, rchg, rops>>

(* The outcome of an attempt that does not return: the bookkeeping of      *)
(* log.rs open_counting.  `l` is the length the attempt reports, `last`    *)
(* its candidate (or CHANGED, SHORTL), `dam` the record that did not check. *)
Outer(r, l, last, dam, changed, short) ==
    LET o == O[r]
        \* log.rs open_counting: the same record named by two consecutive
        \* attempts that differ in their length or their last candidate
        damRule == dam # -1 /\ o.prevDam[1] = dam
                   /\ (o.prevDam[2] # l \/ o.prevDam[3] # last)
        seen2 == Append(o.seen, <<l, last>>)
        n == Len(seen2)
        final == IF damRule THEN "corrupt"
                 ELSE IF n > RESTARTS
                      \* the last two attempts (log.rs `seen[n - 1] != seen[n - 2]` on a
                      \* 0-indexed Vec; a TLA+ sequence is 1-indexed)
                      THEN IF changed \/ seen2[n] # seen2[n - 1] THEN "evicted"
                           ELSE IF short THEN "ioerr" ELSE "corrupt"
                      ELSE "-"
    IN IF final # "-"
       THEN Done(r, [NoOpened EXCEPT !.t = final])
       ELSE /\ O' = Upd(O, r, [o EXCEPT !.seen = seen2,
                                   !.prevDam = IF dam # -1 THEN <<dam, l, last>> ELSE <<-1, -1, -1>>])
            /\ rpc' = Upd(rpc, r, "o_len")
            /\ UNCHANGED <<rop, rsub, rcap, view, rx, rres, rsave, rseen, rchg, rbad, rops>>

(* A restart.  One on a record that does not check reads the length again *)
(* first (log.rs `attempt`): the record counts towards the repeated-       *)
(* damaged-record rule only on an unchanged length, and otherwise the      *)
(* attempt is a changed one.                                               *)
Restart(r, last, dam) ==
    IF dam = -1 \/ MutNoDamLen
    THEN /\ A' = A
         /\ Outer(r, A[r].L, last, dam, FALSE, FALSE)
    ELSE /\ A' = Upd(A, r, [A[r] EXCEPT !.rlast = last, !.rdam = dam])
         /\ rpc' = Upd(rpc, r, "o_damlen")
         /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rsave, rseen, rchg, rbad, rops>>

ODamLen(r) ==
    /\ rpc[r] = "o_damlen"
    /\ LET now == LenFor(r) IN
       /\ A' = A
       /\ IF SameLen(r, now)
          THEN Outer(r, A[r].L, A[r].rlast, A[r].rdam, FALSE, FALSE)
          ELSE Outer(r, now, CHANGED, -1, TRUE, FALSE)
    /\ RUnch

(* A read inside the attempt's length met the end of the file. *)
ShortOuter(r) ==
    LET now == LenFor(r) IN
    Outer(r, now, IF SameLen(r, now) THEN SHORTL ELSE CHANGED, -1, ~SameLen(r, now), SameLen(r, now))

OChunk(r) ==
    /\ rpc[r] = "o_chunk"
    /\ IF len < A[r].L
       THEN /\ A' = A
            /\ ShortOuter(r)
       ELSE /\ A' = Upd(A, r, [A[r] EXCEPT !.ch = [i \in Cells |-> IF i < A[r].L THEN cells[i] ELSE Zero]])
            /\ rpc' = Upd(rpc, r, "o_core")
            /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rsave, rseen, rchg, rbad, rops>>
    /\ RUnch

(* Steps 2 to 5: compute from what has been read; read one more frame when *)
(* the computation needs it.                                               *)
OCore(r) ==
    /\ rpc[r] = "o_core"
    /\ LET a == A[r]
           out == Core(a.ch, a.fc, a.L)
       IN CASE out.t = "need" ->
                 LET f == FrameRead(cells, len, a.L, out.o) IN
                 IF f.st = "short"
                 THEN /\ A' = A
                      /\ ShortOuter(r)
                 ELSE /\ A' = Upd(A, r, [a EXCEPT !.fc[out.o] = f])
                      /\ UNCHANGED <<rpc, O, rop, rsub, rcap, view, rx, rres, rsave,
                                     rseen, rchg, rbad, rops>>
            [] out.t = "chain" ->
                 /\ A' = Upd(A, r, [a EXCEPT !.nodes = out.nodes])
                 /\ rpc' = Upd(rpc, r, "o_build")
                 /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rsave, rseen, rchg, rbad, rops>>
            [] out.t = "restart" -> Restart(r, out.last, out.dam)
            [] out.t = "corrupt" ->
                 /\ A' = A
                 /\ rsave' = Upd(rsave, r, out.key)
                 /\ rpc' = Upd(rpc, r, "o_errlen")
                 /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rseen, rchg, rbad, rops>>
    /\ RUnch

OBuild(r) ==
    /\ rpc[r] = "o_build"
    /\ LET a == A[r]
           b == Build(cells, len, a.L, a.nodes)
       IN CASE b.t = "short" ->
                 /\ A' = A
                 /\ ShortOuter(r)
            [] b.t = "restart" -> Restart(r, b.last, b.dam)
            [] b.t = "changed" ->
                 /\ A' = A
                 /\ Outer(r, a.L, CHANGED, -1, TRUE, FALSE)
            [] b.t = "corrupt" ->
                 /\ A' = A
                 /\ rsave' = Upd(rsave, r, b.key)
                 /\ rpc' = Upd(rpc, r, "o_errlen")
                 /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rseen, rchg, rbad, rops>>
            [] b.t = "opened" ->
                 /\ A' = Upd(A, r, [a EXCEPT !.op = b])
                 /\ IF b.end # a.L /\ rcap[r] < 0 /\ ~MutNoStep6
                    THEN /\ rpc' = Upd(rpc, r, "o_s6len")
                         /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rsave, rseen,
                                        rchg, rbad, rops>>
                    ELSE Done(r, b)
    /\ RUnch

(* Step 6: read the length again. *)
OS6Len(r) ==
    /\ rpc[r] = "o_s6len"
    /\ IF SameLen(r, len)
       THEN /\ A' = A /\ Done(r, A[r].op)
       ELSE /\ A' = Upd(A, r, [A[r] EXCEPT !.now = len])
            /\ rpc' = Upd(rpc, r, "o_s6head")
            /\ UNCHANGED <<O, rop, rsub, rcap, view, rx, rres, rsave, rseen, rchg, rbad, rops>>
    /\ RUnch

(* Step 6: the head at E reaching past L (being_written), or, on zeros, a    *)
(* whole record at E numbered next (written_after).                        *)
OS6Head(r) ==
    /\ rpc[r] = "o_s6head"
    /\ LET a == A[r]
           op == a.op
           E == op.end
           bw == /\ E + 1 <= a.now /\ E < len /\ E < N
                 /\ IsHead(cells[E])
                 /\ E + rec[cells[E][1]].len > a.L
           f == FrameRead(cells, len, a.L, E)
           wa == /\ Variant = "zeros"
                 /\ op.end = op.clEnd
                 /\ f.st = "ok"
                 /\ (MutNoNumberCheck \/ f.num = op.clNum + 1)
                 /\ (f.kind # "C" \/ BlobOK(cells, len, f))
           waShort == Variant = "zeros" /\ op.end = op.clEnd /\ ~bw /\ f.st = "short"
       IN /\ A' = A
          /\ IF bw \/ wa THEN Done(r, op)
             ELSE IF waShort
                  THEN ShortOuter(r)
                  ELSE Outer(r, a.now, CHANGED, -1, TRUE, FALSE)
    /\ RUnch

Outer2(r, now) ==
    LET o == [O[r] EXCEPT !.prevErr = rsave[r]]
        seen2 == Append(o.seen, <<now, CHANGED>>)
        n == Len(seen2)
    IN IF n > RESTARTS
       THEN Done(r, [NoOpened EXCEPT !.t = "evicted"])
       ELSE /\ O' = Upd(O, r, [o EXCEPT !.seen = seen2, !.prevDam = <<-1, -1, -1>>])
            /\ rpc' = Upd(rpc, r, "o_len")
            /\ UNCHANGED <<rop, rsub, rcap, view, rx, rres, rsave, rseen, rchg, rbad, rops>>

(* "Errors and the length": the error stands if the length is unchanged   *)
(* or the attempt before restarted on the same error.                      *)
OErrLen(r) ==
    /\ rpc[r] = "o_errlen"
    /\ LET now == LenFor(r)
           key == rsave[r]
           equal == A[r].lastErr = key /\ ~(FixNoIndexError /\ key[1] = "noindex")
       IN /\ A' = A
          /\ IF SameLen(r, now) \/ equal
             THEN Done(r, [NoOpened EXCEPT !.t = "corrupt"])
             ELSE Outer2(r, now)
    /\ RUnch

(* A reader starts an operation: the first open, a refresh, or a read. *)
StartOp(r) ==
    /\ rpc[r] = "idle"
    /\ \/ /\ ~view[r].ok
          /\ rops[r] > 0 \/ rop[r] = "-"
          /\ rop' = Upd(rop, r, "open")
          /\ BeginOpen(r, "view", -1)
          /\ UNCHANGED rx
       \/ /\ view[r].ok /\ rops[r] > 0
          /\ rop' = Upd(rop, r, "refresh")
          /\ rpc' = Upd(rpc, r, "f_len")
          /\ UNCHANGED <<rsub, rcap, O, rx>>
       \/ /\ view[r].ok /\ rops[r] > 0
          /\ \E x \in view[r].cat :
               /\ rx' = Upd(rx, r, x)
               /\ rop' = Upd(rop, r, "read")
               /\ rpc' = Upd(rpc, r, "r_blob")
               /\ UNCHANGED <<rsub, rcap, O>>
    /\ rops' = Upd(rops, r, IF rop[r] = "-" THEN rops[r] ELSE rops[r] - 1)
    /\ rseen' = Upd(rseen, r, CurLog)
    /\ rchg' = Upd(rchg, r, NoChg)
    /\ rres' = Upd(rres, r, "-")
    /\ RUnch
    /\ UNCHANGED <<view, A, rsave, rbad>>

(* §12.1 refresh: the length and the tail of the view's last record. *)
FLen(r) ==
    /\ rpc[r] = "f_len"
    /\ LET v == view[r]
           tailOK == v.end - 1 < len /\ cells[v.end - 1] = <<v.lastId, rec[v.lastId].len - 1>>
       IN IF len = v.end /\ tailOK
          THEN /\ rpc' = Upd(rpc, r, "idle") /\ rres' = Upd(rres, r, "ok")
               /\ UNCHANGED <<rsub, rcap, O, A>>
          ELSE IF len > v.end /\ tailOK
               THEN /\ rpc' = Upd(rpc, r, "f_fwd")
                    /\ A' = Upd(A, r, [NoA EXCEPT !.L = len])
                    /\ UNCHANGED <<rsub, rcap, O, rres>>
               ELSE /\ BeginOpen(r, "view", -1) /\ UNCHANGED <<A, rres>>
    /\ RUnch
    /\ UNCHANGED <<rop, view, rx, rsave, rseen, rchg, rbad, rops>>

(* append_forward: the records after the view's last record `p`, stepping *)
(* over a lost marker as the open does (§2.4).                             *)
RECURSIVE Fwd(_, _, _)
Fwd(l, p, acc) ==
    LET f == FrameRead(cells, len, l, p.end)
        h == FrameRead(cells, len, l, p.end + 1) IN
    IF f.st = "short" THEN [t |-> "eof", fr |-> acc]
    ELSE IF f.st = "ok" /\ f.num = p.num + 1 THEN Fwd(l, f, Append(acc, f))
    ELSE IF f.st = "ok" \/ p.end + 1 >= N THEN [t |-> "ok", fr |-> acc]
    ELSE IF h.st = "short" THEN [t |-> "eof", fr |-> acc]
    ELSE IF LostMarker(p, f, h) THEN Fwd(l, h, Append(acc, h))
    ELSE [t |-> "ok", fr |-> acc]

(* The record ending at the end of the file `l`: the index it names. *)
IndexAtEnd(l) ==
    IF l - 1 >= len THEN [t |-> "eof"]
    ELSE LET w == cells[l - 1] IN
         IF ~IsTail(w) THEN [t |-> "none"]
         ELSE LET f == FrameRead(cells, len, l, l - rec[w[1]].len) IN
              IF f.st = "short" THEN [t |-> "eof"]
              ELSE IF f.st # "ok" \/ f.end # l THEN [t |-> "none"]
              ELSE [t |-> "some", idx |-> Anchor(f)]

(* append_forward, in one step. *)
FFwd(r) ==
    /\ rpc[r] = "f_fwd"
    /\ LET v == view[r]
           l == A[r].L
           fw == Fwd(l, [end |-> v.end, num |-> v.lastNum, kind |-> v.lastKind,
                         idx |-> rec[v.lastId].idx], <<>>)
           fr0 == fw.fr
           n0 == Len(fr0)
           dropBlob == n0 > 0 /\ fr0[n0].kind = "C" /\ ~BlobOK(cells, len, fr0[n0])
           fr1 == IF dropBlob THEN SubSeq(fr0, 1, n0 - 1) ELSE fr0
           n1 == Len(fr1)
           dropSync == r \in Pub /\ n1 > 0 /\ fr1[n1].kind = "C" /\ HeldBack(fr1[n1].end, fr1[n1].id)
           fr == IF dropSync THEN SubSeq(fr1, 1, n1 - 1) ELSE fr1
           ie == IndexAtEnd(l)
           keepEmpty == IF Variant = "zeros"
                        THEN CASE ie.t = "eof" -> FALSE
                               [] ie.t = "some" -> ie.idx < v.end
                               [] OTHER -> l = v.olen
                        ELSE CASE ie.t = "eof" -> FALSE
                               [] ie.t = "some" -> ~(ie.idx >= v.end)
                               [] OTHER -> TRUE
       IN IF fw.t = "eof" THEN BeginOpen(r, "view", -1) /\ UNCHANGED <<view, rres, rbad>>
          ELSE IF n0 = 0
          THEN IF keepEmpty
               THEN /\ rpc' = Upd(rpc, r, "idle") /\ rres' = Upd(rres, r, "ok")
                    /\ UNCHANGED <<view, rsub, rcap, O, rbad>>
               ELSE BeginOpen(r, "view", -1) /\ UNCHANGED <<view, rres, rbad>>
          ELSE LET n == Len(fr)
                   nv == IF n = 0 THEN v
                         ELSE [v EXCEPT !.end = fr[n].end, !.lastId = fr[n].id,
                                        !.lastNum = fr[n].num, !.lastKind = fr[n].kind,
                                        !.cat = CatFold(fr, 1, n, v.cat)]
               IN /\ view' = Upd(view, r, nv)
                  /\ rbad' = Upd(rbad, r,
                        IF n = 0 THEN rbad[r]
                        ELSE IF r \in Pub /\ nv.lastKind = "C" /\ nv.lastId \notin syncedIds
                             THEN "unsynced" ELSE rbad[r])
                  /\ rpc' = Upd(rpc, r, "idle") /\ rres' = Upd(rres, r, "ok")
                  /\ UNCHANGED <<rsub, rcap, O>>
    /\ A' = A
    /\ RUnch
    /\ UNCHANGED <<rop, rx, rsave, rseen, rchg, rops>>

(* §12.2, §12.3: read the blob of an item the view names. *)
BlobCell(x) == rec[x].off + (IF rec[x].len = 3 THEN 1 ELSE 0)
BlobPart(x) == IF rec[x].len = 3 THEN 1 ELSE 0
BlobNow(x) == BlobCell(x) < len /\ cells[BlobCell(x)] = <<x, BlobPart(x)>>

RBlob(r) ==
    /\ rpc[r] = "r_blob"
    /\ IF BlobNow(rx[r])
       THEN /\ rres' = Upd(rres, r, "ok") /\ rpc' = Upd(rpc, r, "idle")
            /\ UNCHANGED <<rsub, rcap, O>>
       ELSE /\ BeginOpen(r, "fresh", -1) /\ UNCHANGED rres
    /\ RUnch
    /\ UNCHANGED <<rop, view, A, rx, rsave, rseen, rchg, rbad, rops>>

RBlob2(r) ==
    /\ rpc[r] = "r_blob2"
    /\ rres' = Upd(rres, r, IF BlobNow(rx[r]) THEN "ok" ELSE "corrupt")
    /\ rpc' = Upd(rpc, r, "idle")
    /\ RUnch
    /\ UNCHANGED <<rop, rsub, rcap, view, A, O, rx, rsave, rseen, rchg, rbad, rops>>

ReaderStep(r) ==
    \/ StartOp(r) \/ OLen(r) \/ OChunk(r) \/ OCore(r) \/ OBuild(r) \/ OS6Len(r)
    \/ OS6Head(r) \/ OErrLen(r) \/ ODamLen(r) \/ FLen(r) \/ FFwd(r) \/ RBlob(r) \/ RBlob2(r)

-----------------------------------------------------------------------------
WriterStep ==
    \/ \E l \in {1, 3} : CommitAdd(l)
    \/ \E x \in wcat : CommitKill(x)
    \/ WriteIndex \/ Close \/ CloseRecord
    \/ Trunc \/ Write \/ Ext \/ SyncDone \/ SyncFailed \/ Marker \/ MarkerWrite
    \/ \E k \in wknown, kh \in BOOLEAN, kt \in BOOLEAN : Punch(k, kh, kt)
    \/ CloseTrunc \/ ClosePunch \/ CloseZero \/ CloseTailSync \/ CloseSync \/ Kill \/ Power \/ Reopen \/ OpenExt

(* Writer enablement depends only on the non-reader state. ReaderStep    *)
(* preserves that state, so a disabled writer remains disabled forever. *)
(* This also folds quota-exhausted idle writers, not just stopped handles.*)
InactiveWriterView == IF ENABLED WriterStep THEN wVars ELSE <<wpc, wend>>
NoPowerIdleView == IF PowerLoss THEN vars
                   ELSE <<cells, len, (dlen \in 0..N), rec, nextId, syncedIds,
                          InactiveWriterView, gVars, rVars>>

Next == WriterStep \/ \E r \in Readers : ReaderStep(r)

Spec == Init /\ [][Next]_vars

\* Liveness: the writer's in-flight steps and every reader step are fair.
WriterInFlight == MarkerWrite \/ Trunc \/ Write \/ Ext \/ SyncDone \/ SyncFailed \/ CloseRecord
                  \/ CloseTrunc \/ ClosePunch \/ CloseZero \/ CloseTailSync \/ CloseSync \/ OpenExt
FairSpec == Spec /\ WF_vars(WriterInFlight) /\ \A r \in Readers : WF_vars(ReaderStep(r) /\ rpc[r] # "idle")

-----------------------------------------------------------------------------
(* A state constraint for the *_shape7 configs: the writer's records after *)
(* the first Index are, in order, two 1-cell commits, then Index, commit,  *)
(* Index, commit and Index: finding 7's log, in which the second commit    *)
(* can kill the first's item, leaving dead records right after the first   *)
(* Index.  The order of writer, punch and reader steps stays free.         *)
Shape7 == \A id \in 3..MaxId :
              id < nextId => /\ rec[id].len = 1
                             /\ rec[id].kind = IF id \in {5, 7, 9} THEN "I" ELSE "C"

(* Focused close regression: a live item, Index, Closed, then a failed   *)
(* long append after reopening. Its bytes can survive past Closed.        *)
ShapeClose == \A id \in 3..MaxId :
                  id < nextId => /\ rec[id].kind = CASE id = 4 -> "I"
                                                          [] id = 5 -> "X"
                                                          [] OTHER -> "C"
                                 /\ rec[id].len = (IF id = 6 THEN 3 ELSE 1)
                                 /\ (id = 3 => rec[id].item)

(* A reachability probe: first close must succeed with trailing zeros;    *)
(* readers start only once it has closed. Reopens must be from closed,    *)
(* not from a failed close/append. A counterexample proves the reader    *)
(* opened the padded log, read its live item, and a writer reopened it.  *)
CloseReadCoverage ==
    /\ ShapeClose
    /\ nextId <= 6  \* no new append after Closed in this reachability probe
    /\ wpc # "down"
    /\ (opens = 0 /\ wpc = "closed" => len > wend)
    /\ (opens = 0 /\ wpc # "closed" => \A r \in Readers : rop[r] = "-")
CloseReopenReadUnreachable ==
    ~(opens > 0 /\ \E r \in Readers : /\ rop[r] = "read" /\ rres[r] = "ok"
                                     /\ view[r].lastKind = "X"
                                     /\ view[r].olen > view[r].end)

-----------------------------------------------------------------------------
(* Invariants. *)

TypeOK ==
    /\ len \in 0..N /\ dlen \in 0..N
    /\ wend <= len \/ wpc \in {"down", "refused"}

(* 1 and 4: a read returns its record's bytes or Evicted, never Corrupt:  *)
(* the model has no damage, so Corrupt is a wrong answer.                  *)
NoCorrupt == \A r \in Readers : rres[r] # "corrupt"

(* 2: every view a reader took was the file's log at some instant of the  *)
(* operation; a synced view holds no commit whose sync had not returned.   *)
ViewsSound == \A r \in Readers : rbad[r] = "-"

(* 3: a writer can always open the file again, and finds every            *)
(* acknowledged commit's effect.                                           *)
WriterReopens == ~refused
Durable == ~durBad

(* 4, writer side: no record holding a live item is punched. *)
PunchSafe == ~punchBad

(* 5, as safety: an open of a file nothing changed during it returns a    *)
(* log; a closed file has only zeros after its log (zeros).              *)
QuietOpen == \A r \in Readers :
                (rop[r] \in {"open", "refresh"} /\ rpc[r] = "idle" /\ ~rchg[r].any)
                    => rres[r] \notin {"evicted", "ioerr", "corrupt"}
ClosedHasZeroTail == (Extends /\ wpc = "closed") =>
                        /\ len >= wend
                        /\ \A i \in wend..(len - 1) : cells[i] = Zero
(* With no truncate faults, even a failed truncate sync already cut the tail. *)
ClosedIsLog == (Extends /\ ~Keeps /\ ~TruncFail /\ wpc = "closed") => len = wend

(* 5, liveness, under FairSpec: every reader operation ends (the writer   *)
(* stops after MaxId records, so this includes an open on a file the       *)
(* writer has stopped changing), and a close that starts ends, closed or   *)
(* failed; ClosedHasZeroTail covers either successful cleanup outcome.   *)
OpsEnd == \A r \in Readers : (rpc[r] # "idle") ~> (rpc[r] = "idle")
CloseEnds == (wpc = "ctrunc") ~> (wpc \in {"closed", "down"})

=============================================================================
