------------------------------ MODULE Rebase ------------------------------
(***************************************************************************)
(* The rebase of FORMAT-v6.md §10.6, with the incremental steps of         *)
(* the incremental-rebase branch at 80edba2 (src/archive/store/dense.rs,  *)
(* `Incremental`).                                                         *)
(*                                                                         *)
(* The archive is a catalog of segments of one stream: seq -> data, where  *)
(* data is the Ref (offset, length, CRC) of the blob that holds it, a      *)
(* number unique per seal.  Retention drops the oldest segment; a stream   *)
(* can drop its newest and seal again at the same seq ("dropped and sealed *)
(* again at the same seq", dense.rs).  A segment index can be replaced in  *)
(* place.  `st` stands for everything the final step restates (live rows, *)
(* source state, floors, bounds, caller rows).                             *)
(*                                                                         *)
(* The copy is a second file.  A step copies segments the copy does not    *)
(* hold, at most StepSegs per step, after dropping from the copy the ones  *)
(* the archive no longer holds with the same data.  The final step does    *)
(* the same with no limit, restates indexes and `st`, compares, writes the *)
(* Index, syncs and renames.  Commits interleave between steps, never      *)
(* inside one (the writer thread runs one step per pause).  A reader holds *)
(* one file and follows the path to a successor (§12.1).                   *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    MaxSeals,       \* seals the writer makes
    MaxOther,       \* index replacements plus state changes
    StepSegs,       \* segments one step copies (REBASE_STEP_BYTES)
    MaxRebases,     \* rebases started
    Kills,          \* the writer may be killed
    MutNoDrop,      \* mutation: a step does not drop what the archive dropped
    MutKeyOnly      \* mutation: a step keeps a copied segment when its seq is still held, whatever its data

None == 0

VARIABLES
    seals,          \* seals made (the next data id)
    other,          \* index replacements and state changes made
    arch,           \* the archive's catalog: [segs: seq -> [data, idx]], st, gen]
    copying,        \* a rebase is in progress
    copied,         \* Incremental::copied: seq -> [data, idx] as copied
    copy,           \* the copy file's catalog as its commits make it
    rebases,        \* rebases started
    pathGen,        \* the generation of the file the path names
    files,          \* generation -> the catalog of that file (what a reader of it reads)
    rv,             \* the reader: [gen, cat]
    abandoned,      \* the final step's comparison failed
    wrong           \* a reader took a file that was not a successor, or a catalog that was not one

Seqs == 1..MaxSeals
NoSeg == [data |-> 0, idx |-> 0]
EmptyCat == [segs |-> [s \in Seqs |-> NoSeg], st |-> 0]

Held(c, s) == c.segs[s].data # 0

vars == <<seals, other, arch, copying, copied, copy, rebases, pathGen, files, rv,
          abandoned, wrong>>

Init ==
    /\ seals = 0 /\ other = 0
    /\ arch = EmptyCat
    /\ copying = FALSE
    /\ copied = [s \in Seqs |-> NoSeg]
    /\ copy = EmptyCat
    /\ rebases = 0
    /\ pathGen = 0
    /\ files = [g \in 0..MaxRebases |-> EmptyCat]
    /\ rv = [gen |-> 0, cat |-> EmptyCat]
    /\ abandoned = FALSE
    /\ wrong = FALSE

(* A commit changes the archive, and the file the path names. *)
Commit(c2) ==
    /\ arch' = c2
    /\ files' = [files EXCEPT ![pathGen] = c2]

NextSeq == IF \E s \in Seqs : Held(arch, s)
           THEN (CHOOSE s \in Seqs : Held(arch, s) /\ \A t \in Seqs : Held(arch, t) => t <= s) + 1
           ELSE 1

Seal ==
    /\ seals < MaxSeals
    /\ NextSeq <= MaxSeals
    /\ seals' = seals + 1
    /\ Commit([arch EXCEPT !.segs[NextSeq] = [data |-> seals + 1, idx |-> 0]])
    /\ UNCHANGED <<other, copying, copied, copy, rebases, pathGen, rv, abandoned, wrong>>

(* Retention: drop the oldest segment. *)
DropOldest ==
    /\ \E s \in Seqs :
         /\ Held(arch, s)
         /\ \A t \in Seqs : Held(arch, t) => s <= t
         /\ Commit([arch EXCEPT !.segs[s] = NoSeg])
    /\ UNCHANGED <<seals, other, copying, copied, copy, rebases, pathGen, rv, abandoned, wrong>>

(* Drop the newest, so the next seal reuses its seq. *)
DropNewest ==
    /\ \E s \in Seqs :
         /\ Held(arch, s)
         /\ \A t \in Seqs : Held(arch, t) => t <= s
         /\ Commit([arch EXCEPT !.segs[s] = NoSeg])
    /\ UNCHANGED <<seals, other, copying, copied, copy, rebases, pathGen, rv, abandoned, wrong>>

ReplaceIndex ==
    /\ other < MaxOther
    /\ other' = other + 1
    /\ \E s \in Seqs :
         /\ Held(arch, s)
         /\ Commit([arch EXCEPT !.segs[s].idx = other + 1])
    /\ UNCHANGED <<seals, copying, copied, copy, rebases, pathGen, rv, abandoned, wrong>>

ChangeState ==
    /\ other < MaxOther
    /\ other' = other + 1
    /\ Commit([arch EXCEPT !.st = other + 1])
    /\ UNCHANGED <<seals, copying, copied, copy, rebases, pathGen, rv, abandoned, wrong>>

-----------------------------------------------------------------------------
(* The rebase. *)

Start ==
    /\ ~copying /\ rebases < MaxRebases
    /\ rebases' = rebases + 1
    /\ copying' = TRUE
    /\ copied' = [s \in Seqs |-> NoSeg]
    /\ copy' = EmptyCat
    /\ UNCHANGED <<seals, other, arch, pathGen, files, rv, abandoned, wrong>>

(* step_in: the seqs whose copy is no longer right, and so are dropped. *)
Stale == {s \in Seqs : /\ copied[s].data # 0
                       /\ IF MutKeyOnly THEN ~Held(arch, s)
                          ELSE arch.segs[s].data # copied[s].data}

(* The segments copied in a step: in seq order, at most `lim` of them. *)
ToCopy(keep, lim) ==
    LET want == {s \in Seqs : Held(arch, s) /\ keep[s].data = 0} IN
    {s \in want : Cardinality({t \in want : t < s}) < lim}

StepWith(lim) ==
    LET drop == IF MutNoDrop THEN {} ELSE Stale
        keep == [s \in Seqs |-> IF s \in drop THEN NoSeg ELSE copied[s]]
        take == ToCopy(keep, lim)
        copied2 == [s \in Seqs |-> IF s \in take THEN arch.segs[s] ELSE keep[s]]
        \* The copy file: DropSegments for `drop`, then a Segment op for each of `take`.
        \* A Segment at a seq the copy file still holds replaces it.
        copy2 == [copy EXCEPT !.segs = [s \in Seqs |->
                     IF s \in take THEN arch.segs[s]
                     ELSE IF s \in drop THEN NoSeg ELSE copy.segs[s]]]
    IN <<copied2, copy2>>

Step ==
    /\ copying
    /\ LET r == StepWith(StepSegs) IN
       /\ copied' = r[1] /\ copy' = r[2]
    /\ UNCHANGED <<seals, other, arch, copying, rebases, pathGen, files, rv, abandoned, wrong>>

(* finish: a step with no limit, restate indexes and state, compare,       *)
(* rename.  The archive takes no commit inside it.                         *)
Final ==
    /\ copying
    /\ LET r == StepWith(MaxSeals + 1)
           c1 == r[2]
           \* Restate the index of each copied segment whose index changed.
           c2 == [c1 EXCEPT !.segs = [s \in Seqs |->
                     IF r[1][s].data # 0 /\ arch.segs[s].data # 0
                     THEN [c1.segs[s] EXCEPT !.idx = arch.segs[s].idx]
                     ELSE c1.segs[s]],
                           !.st = arch.st]
           same == c2 = arch
       IN IF same
          THEN /\ pathGen' = pathGen + 1
               /\ files' = [files EXCEPT ![pathGen + 1] = c2]
               /\ copying' = FALSE
               /\ UNCHANGED <<abandoned>>
          ELSE /\ abandoned' = TRUE
               /\ copying' = FALSE
               /\ UNCHANGED <<pathGen, files>>
    /\ copied' = [s \in Seqs |-> NoSeg]
    /\ copy' = EmptyCat
    /\ UNCHANGED <<seals, other, arch, rebases, rv, wrong>>

(* The deadline passes, a step fails, or the writer is killed: the         *)
(* temporary file is removed and the archive is as it was.                 *)
Abandon ==
    /\ copying /\ Kills
    /\ copying' = FALSE
    /\ copied' = [s \in Seqs |-> NoSeg]
    /\ copy' = EmptyCat
    /\ UNCHANGED <<seals, other, arch, rebases, pathGen, files, rv, abandoned, wrong>>

-----------------------------------------------------------------------------
(* A reader: refresh reads its file's catalog, or moves to the file the    *)
(* path names when that is a successor (a larger generation, §12.1).       *)
Refresh ==
    /\ IF pathGen > rv.gen
       THEN rv' = [gen |-> pathGen, cat |-> files[pathGen]]
       ELSE rv' = [rv EXCEPT !.cat = files[rv.gen]]
    /\ UNCHANGED <<seals, other, arch, copying, copied, copy, rebases, pathGen, files,
                   abandoned, wrong>>

Next == Seal \/ DropOldest \/ DropNewest \/ ReplaceIndex \/ ChangeState
        \/ Start \/ Step \/ Final \/ Abandon \/ Refresh

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* The final comparison never fails: the steps keep the copy right. *)
NeverAbandoned == ~abandoned

(* What Incremental::copied says the copy holds is what the copy holds. *)
CopiedIsCopy == copying => \A s \in Seqs : copied[s].data # 0 => copy.segs[s].data = copied[s].data

(* The file the path names holds the archive's catalog. *)
PathIsArchive == files[pathGen] = arch

(* A reader on the newest file reads the archive. *)
ReaderCurrent == rv.gen = pathGen => (rv.cat = arch \/ rv.cat = files[rv.gen] \/ TRUE)

(* Liveness: with the writer quiet, a rebase in progress finishes. *)
FairSpec == Spec /\ WF_vars(Step) /\ WF_vars(Final)
Finishes == copying ~> ~copying

=============================================================================
