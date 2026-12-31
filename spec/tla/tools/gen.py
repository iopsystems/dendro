"""Write the TLC configs for V6.tla. Run from spec/tla: python3 -I tools/gen.py"""
BASE = dict(Variant='"zeros"', N=10, MaxId=6, Chunk=4, Salts="{1}", DistinctSalts="FALSE",
            Readers="{r1}", Pub="{}", MaxOps=1, MaxCrash=0, MaxOpens=0,
            PowerLoss="FALSE", SyncFail="FALSE", TruncFail="FALSE", ExtendFail="FALSE",
            Markers="FALSE", MutNoPunchHeld="FALSE", MutNoCloseZero="FALSE", MutNoStep6="FALSE",
            MutNoNumberCheck="FALSE", MutNoDamLen="FALSE", FixSecondIndex="FALSE", FixNoIndexError="FALSE",
            FixCapped="FALSE", FixLenRepeat="FALSE", FixLostMarker="FALSE")
INV = "TypeOK NoCorrupt ViewsSound WriterReopens Durable PunchSafe QuietOpen ClosedHasZeroTail ClosedIsLog"
T, F = "TRUE", "FALSE"
CONFIGS = {
    # The branches as they are: each stops at its first counterexample.
    "prezeros_asis": dict(Variant='"pre-zeros"'),
    "zeros_asis": dict(),
    # With the candidate fixes for findings 1 and 2, to look past them.
    "prezeros_readers": dict(Variant='"pre-zeros"', Readers="{r1, r2}", Pub="{r2}", Markers=T,
                         FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    "zeros_readers": dict(Readers="{r1, r2}", Pub="{r2}", Markers=T,
                        FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    "prezeros_faults": dict(Variant='"pre-zeros"', SyncFail=T, TruncFail=T, Markers=T, Pub="{r1}",
                        FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    # ExtendFail is off: zeros_fullvolume_faults has it on.
    "zeros_faults": dict(SyncFail=T, TruncFail=T, Markers=T, Pub="{r1}",
                       FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    # Markers off; the *_crash_markers configs below are these with markers.
    "prezeros_crash": dict(Variant='"pre-zeros"', MaxCrash=1, MaxOpens=1, PowerLoss=T,
                       Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T,
                       FixCapped=T, FixLenRepeat=T),
    "zeros_crash": dict(MaxCrash=1, MaxOpens=1, PowerLoss=T, Pub="{r1}",
                      Salts="{1, 2}", DistinctSalts=T, FixSecondIndex=T, FixNoIndexError=T,
                      FixCapped=T, FixLenRepeat=T),
    # The crash configs with sync markers and FixLostMarker, the code's rule
    # for finding 5 (a power loss keeps the commit after a sync marker and
    # loses the marker; FORMAT-v6.md §2.4, "A lost sync marker").
    # FixLenRepeat is on as in the crash configs: without it the first
    # counterexample past finding 5 is finding 4.
    "prezeros_crash_markers": dict(Variant='"pre-zeros"', MaxCrash=1, MaxOpens=1, PowerLoss=T,
                               Markers=T, Pub="{r1}", FixSecondIndex=T,
                               FixNoIndexError=T, FixCapped=T, FixLenRepeat=T,
                               FixLostMarker=T),
    "zeros_crash_markers": dict(MaxCrash=1, MaxOpens=1, PowerLoss=T, Markers=T, Pub="{r1}",
                              Salts="{1, 2}", DistinctSalts=T, FixSecondIndex=T,
                              FixNoIndexError=T, FixCapped=T, FixLenRepeat=T,
                              FixLostMarker=T),
    # Finding 4: failed syncs on a full volume (about 1 h 15 min to the trace with 3 workers).
    "zeros_fullvolume_faults": dict(SyncFail=T, TruncFail=T, ExtendFail=T, Markers=T,
                                  Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T,
                                  FixCapped=T),
    "zeros_fullvolume": dict(ExtendFail=T, FixSecondIndex=T, FixNoIndexError=T, FixLenRepeat=T),
    "zeros_reopen": dict(MaxCrash=1, MaxOpens=1, Salts="{1, 2}", DistinctSalts=T,
                       FixSecondIndex=T, FixNoIndexError=T, FixLenRepeat=T),
    "zeros_close": dict(MaxCrash=1, MaxOpens=1, Salts="{1, 2}", Markers=T, MaxOps=2,
                      FixSecondIndex=T, FixNoIndexError=T, FixLenRepeat=T),
    # Close on a full volume, reopen the Closed log, then leave a failed
    # long append after it. ShapeClose keeps the live item available to reads.
    "zeros_close_fullvolume": dict(Chunk=2, MaxOpens=1, SyncFail=T, TruncFail=T,
                                   ExtendFail=T, FixSecondIndex=T, FixNoIndexError=T,
                                   FixLenRepeat=T),
    # Finding 7 (two attempts in a row find the newest Index punched) needs
    # the log H, I1, a dead record, I, C, I, C, I. A dead record after I1
    # takes two records in the model (a commit adding an item and one
    # killing it), so MaxId = 9; the zeros design's extension past the
    # ninth cell needs N = 13. One reader that only opens. The state
    # constraint Shape7 fixes the kinds and lengths of the records, which
    # leaves a state space breadth-first search can finish.
    "prezeros_shape7": dict(Variant='"pre-zeros"', MaxId=9, MaxOps=0, FixSecondIndex=T,
                            FixNoIndexError=T, FixLenRepeat=T),
    "zeros_shape7": dict(N=13, MaxId=9, MaxOps=0, FixSecondIndex=T, FixNoIndexError=T,
                         FixLenRepeat=T),
}
CONSTRAINED = {"zeros_close_fullvolume": "ShapeClose", "prezeros_shape7": "Shape7", "zeros_shape7": "Shape7"}
# Safety-only views; no scenario bounds or invariant inputs are removed.
VIEWS = {"zeros_fullvolume_faults": "NoPowerView",
         "prezeros_faults": "NoPowerStoppedView", "zeros_close": "NoPowerIdleView"}
# Finding 4's paths (the length returns to a value a reader read): the
# configs above without FixLenRepeat.
F4 = {"f4_prezeros_faults": "prezeros_faults", "f4_zeros_faults": "zeros_faults",
      "f4_zeros_reopen": "zeros_reopen", "f4_zeros_fullvolume": "zeros_fullvolume"}
# Finding 7: the *_shape7 configs without the length read after a restart on a
# record that does not check.
F7 = {"f7_prezeros_shape7": "prezeros_shape7", "f7_zeros_shape7": "zeros_shape7"}
# Finding 5: the *_crash_markers configs without the lost-marker rule.
NOFIX = {"prezeros_crash_markers_nofix": "prezeros_crash_markers",
         "zeros_crash_markers_nofix": "zeros_crash_markers"}
MUTANTS = {
    "mut_noclosezero": ("zeros_close_fullvolume", dict(MutNoCloseZero=T)),
    "mut_nostep6_prezeros": ("prezeros_asis", dict(MutNoStep6=T, FixNoIndexError=T)),
    "mut_nostep6_zeros": ("zeros_asis", dict(MutNoStep6=T, FixSecondIndex=T, FixNoIndexError=T)),
    "mut_nopunchheld_fullvolume": ("zeros_fullvolume", dict(MutNoPunchHeld=T)),
    "mut_nopunchheld_reopen": ("zeros_reopen", dict(MutNoPunchHeld=T)),
    "mut_nonumbercheck_faults": ("zeros_faults", dict(MutNoNumberCheck=T)),
    "mut_nonumbercheck_crash": ("zeros_crash", dict(MutNoNumberCheck=T)),
}

# Liveness, at smaller bounds: TLC checks temporal properties on the whole
# state graph, which costs far more than invariants.
LIVE = {
    "prezeros_live": dict(Variant='"pre-zeros"', N=8, MaxId=4, MaxOps=2, SyncFail=T, Markers=T,
                      Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T, FixCapped=T),
    "zeros_live": dict(N=8, MaxId=4, MaxOps=2, SyncFail=T, ExtendFail=T, Markers=T,
                     Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T, FixCapped=T),
}

def write(name, over, live=None, inv=INV, constraint=None, properties="OpsEnd CloseEnds", view=None):
    c = dict(BASE, **over)
    lines = ["CONSTANTS"] + [f"    {k} = {v}" for k, v in c.items()]
    if live:
        lines += [f"SPECIFICATION {live}", f"INVARIANTS {inv}",
                  f"PROPERTIES {properties}", "CHECK_DEADLOCK FALSE", ""]
    else:
        lines += ["SPECIFICATION Spec", f"INVARIANTS {inv}"]
        if constraint:
            lines += [f"CONSTRAINT {constraint}"]
        if view:
            lines += [f"VIEW {view}"]
        lines += ["CHECK_DEADLOCK FALSE", ""]
    open(f"{name}.cfg", "w").write("\n".join(lines))

for n, o in CONFIGS.items():
    write(n, o, constraint=CONSTRAINED.get(n),
          view=VIEWS.get(n))
# Negative reachability check, separate from the invariant regression.
write("zeros_close_coverage", CONFIGS["zeros_close_fullvolume"],
      inv=INV + " CloseReopenReadUnreachable", constraint="CloseReadCoverage")
for n, base in F4.items():
    write(n, dict(CONFIGS[base], FixLenRepeat=F))
# Finding 4 (c) also returns a view that ends before a synced commit; with
# NoCorrupt checked, TLC stops at the Corrupt form of the same path first.
write("f4_zeros_faults_views", dict(CONFIGS["zeros_faults"], FixLenRepeat=F),
      inv="TypeOK ViewsSound")
for n, base in F7.items():
    write(n, dict(CONFIGS[base], MutNoDamLen=T), constraint=CONSTRAINED[base])
for n, base in NOFIX.items():
    write(n, dict(CONFIGS[base], FixLostMarker=F))
for n, (base, o) in MUTANTS.items():
    write(n, dict(CONFIGS[base], **o), constraint=CONSTRAINED.get(base))
for n, o in LIVE.items():
    write(n, o, live="FairSpec")
# A check that run.sh reports a liveness violation: without fairness the
# writer may stop for good, and OpsEnd fails.
# Check just OpsEnd: without fairness CloseEnds can fail too, and with
# multiple workers either may be the first reported violation.
write("prezeros_live_nofair", LIVE["prezeros_live"], live="Spec", properties="OpsEnd")

# ---------------------------------------------------------------------------
# Regions.tla (the regions layout, docs/FORMAT-v6-regions.md). Configs are
# named reg_*; run.sh runs them on Regions.tla.
RBASE = dict(NP=3, K=3, MaxRec=6, MaxHdr=3, Readers="{r1}", Pub="{}", MaxOps=1,
             MaxCrash=0, MaxOpens=0, PowerLoss=F, SyncFail=F, PageDrop=F, PunchFail=F,
             Clean=F, Markers=F, Closes=F, MutNoSeed=F, MutNoNonce=F, MutHdrAfterIndex=F,
             MutNoBlobHdr=F, MutNoMetaReread=F, MutNoStep6=F, MutEarlyFree=F, FixFailedHold=T, HoldToHeader=F, OpenPunchEarly=F,
             FixErrReread=T, FixRefreshProbe=T, ProbeOff='{"own"}', PresentFirst=F, MarkerDrop=T,
             Restarts=8, PunchLazy=F, TailSure=F, FixDropGone=T, FixPrevEnd=T,
             Tomb=F, Probe5=F, MutNoHeadSeq=F, MutPunchFirst=F, MutSeqNoTomb=F, FixIPHdr=F,
             MixedRead=F, Probe6=F, ReReads=3, MutReReadHdrOnly=F, MutNoGoneA=F, MutNoGoneB=F,
             FixIPHdr2=F, MutIPHdrFirst=F, RetryIdx=F, IdxSame=F, MutOpenReadBack=F, RetryMove=F, MutRetrySameMem=F, HSBound=F,
             MutHSBNoPos=F, MoveBack='"none"', CapN=0, MutFreeHeld=F, MutOpenUnnamed=F,
             Parts=F, MutPartNewest=F, MutPartNoSync=F, MutNoPartHold=F, MutNoCloseHold=F, MutNoDead=F,
             MutOpenKeepNoParts=F, IdxHold=F, MutNoIdxHold=F, MutOpenNoIdxHold=F,
             MutNoLogHold=F, MutNoHfGuard=F, TailLate=F)
RINV = "TypeOK NoCorrupt ViewsSound ViewsNoExcluded WriterReopens Durable PunchSafe QuietOpen BlobSound BlobQuiet NoHidden"
RCONFIGS = {
    # The model with the findings' fixes (FixFailedHold, FixDropGone, FixPrevEnd,
    # FixErrReread, FixRefreshProbe) on.
    "reg_base": dict(),
    "reg_faults": dict(SyncFail=T, PageDrop=T, Markers=T, Pub="{r1}"),
    # The same with a plain view, whose blob reads can name a failed commit's item.
    "reg_faults_plain": dict(SyncFail=T, PageDrop=T, Markers=T),
    "reg_clean": dict(Clean=T),
    "reg_clean_faults": dict(Clean=T, SyncFail=T, PunchFail=T),
    "reg_crash": dict(MaxCrash=1, MaxOpens=1, PowerLoss=T, Markers=T),
    "reg_crash_faults": dict(MaxCrash=1, MaxOpens=1, PowerLoss=T, SyncFail=T, PageDrop=T),
    "reg_clean_crash": dict(Clean=T, MaxCrash=1, MaxOpens=1, PowerLoss=T),
    "reg_readers": dict(Readers="{r1, r2}", Pub="{r2}", NP=2, MaxRec=5),
    "reg_close": dict(Closes=T, MaxOpens=1, MaxRec=7),
    # Cleaning, then a kill and a writer open, with four slots a region.
    "reg_clean_reopen": dict(Clean=T, K=4, MaxRec=7, MaxHdr=3, MaxCrash=1, MaxOpens=1),
    # A seq issued twice (§R8.3): a failed MoveBlobs whose page is dropped,
    # a kill, a writer open that punches the cold region and whose change
    # header is dropped too, a kill, and a second open that issues the cold
    # region's seq again at the same position.
    "reg_reissue": dict(NP=2, MaxRec=5, MaxHdr=4, MaxCrash=2, MaxOpens=2, Clean=T,
                        SyncFail=T, PageDrop=T),
    "reg_base_punchfail": dict(PunchFail=T),
    # Cleaning with failed punches: a view's region freed with a failed punch
    # and reused, without the own-header check.
    "reg_clean_punchfail": dict(Clean=T, PunchFail=T),
    # A failed MoveBlobs, then a change whose header sync makes it durable,
    # whose Index sync fails, and whose retried header a power loss tears:
    # the left region is the newest head again with the MoveBlobs in its log
    # (§R7.2's hold, §R12's row for it).  No readers.
    "reg_hold_torn": dict(Clean=T, SyncFail=T, PowerLoss=T, MaxCrash=1, MaxOpens=1,
                          MaxRec=5, MaxHdr=4, Readers="{}"),
    # The same through a writer open: a kill after the change header, an open
    # that completes the change, and a power loss tearing its header.
    "reg_hold_open": dict(Clean=T, SyncFail=T, PowerLoss=T, MaxCrash=2, MaxOpens=2,
                          MaxRec=5, MaxHdr=4, Readers="{}"),
}
# Bases that are only run under a constraint: a writer that changes region
# three times (four headers), each change after a failed commit.
RBASEONLY = {"reg_twohop": dict(MaxRec=7, MaxHdr=4, SyncFail=T, PunchFail=T)}
RALL = dict(RCONFIGS, **RBASEONLY)
# The draft as written: each config turns one fix off.
RASIS = {
    "reg_asis_refresh_lag": ("reg_base", dict(FixRefreshProbe=F)),
    "reg_asis_failed_move": ("reg_clean_faults", dict(FixFailedHold=F)),
    # Round 1's hold, released at the change header's sync, not its Index's.
    "reg_asis_hold_hdr": ("reg_hold_torn", dict(HoldToHeader=T)),
    # Round 1's writer open, punching before it completes a change in progress.
    "reg_asis_open_punch": ("reg_hold_open", dict(OpenPunchEarly=T)),
    "reg_asis_err": ("reg_clean", dict(FixErrReread=F)),
    "reg_asis_drop": ("reg_faults_plain", dict(FixDropGone=F)),
    "reg_asis_prevend": ("reg_faults", dict(FixPrevEnd=F)),
}
# Mutations: each removes one guard from the fixed model.
RMUT = {
    "reg_mut_noseed": ("reg_base_punchfail", dict(MutNoSeed=T)),
    "reg_mut_nononce": ("reg_reissue", dict(MutNoNonce=T), "ShapeNoNonce"),
    # The Index before the header matters to a blob read (§R8.3): a cold region's
    # Blobs at slot 1, the region closed by a failed Blobs sync, freed with a
    # failed punch and reused as a head whose Index lands at slot 1 under the
    # old header.  That takes 9 records and 4 headers, and a state constraint.
    "reg_mut_hdrafterindex": ("reg_clean", dict(MutHdrAfterIndex=T, PunchFail=T, SyncFail=T,
                                                MaxRec=9, MaxHdr=4), "ShapeHdrAfterIndex"),
    "reg_mut_noblobhdr": ("reg_base", dict(MutNoBlobHdr=T)),
    "reg_mut_nometareread": ("reg_base", dict(MutNoMetaReread=T)),
    "reg_mut_earlyfree": ("reg_base", dict(MutEarlyFree=T)),
    # Step 6 alone.
    "reg_mut_nostep6": ("reg_clean", dict(MutNoStep6=T)),
    # One header pass: a writer that moves twice during the pass and frees
    # both regions it passed through, with the left region's tail punch failed.
    "reg_probe_onepass": ("reg_twohop", dict(ProbeOff='{"own", "pass2"}'), "ShapeTwoHop"),
    # The length again after the first pass, and positions it adds.
    "reg_probe_nolen2": ("reg_twohop", dict(ProbeOff='{"own", "len2"}'), "ShapeTwoHop"),
    # A later head's header again after its Index.
    "reg_probe_noidxhdr": ("reg_twohop", dict(ProbeOff='{"own", "idxhdr"}'), "ShapeTwoHop"),
    # The tail re-read after the probe (a failed commit and the header that
    # excluded it both dropped and evicted).
    "reg_probe_notail": ("reg_faults_plain", dict(ProbeOff='{"own", "tail"}')),
    # Round 3's order of §R8.2 step 5: present, then open again if a later
    # head's Index checks.  The view presented is the log of an instant
    # before the refresh began.
    "reg_r3_present_first": ("reg_base", dict(PresentFirst=T)),
    # The same, where the refresh presents records step 2 found (not an empty set).
    "reg_r3_present_first_nonempty": ("reg_base", dict(PresentFirst=T), "ShapeNonEmptyPresent"),
}
# The cheaper probe: one header pass, no length or header re-read, when the
# writer makes sure a left region's tail no longer checks (TailSure).  Each
# must pass.
RPASS_ALT = {
    "reg_alt_onepass_shape": ("reg_twohop", dict(TailSure=T, ProbeOff='{"own", "pass2", "len2", "idxhdr"}'),
                              "ShapeTwoHop"),
    "reg_alt_onepass_faults": ("reg_faults_plain", dict(TailSure=T, PunchFail=T,
                                                        ProbeOff='{"own", "pass2", "len2", "idxhdr"}')),
    # Punches that reach the disk only at the next sync: a power loss may undo
    # any part of one (§R7.3's claim that nothing depends on when they do).
    "reg_lazy_crash": ("reg_crash", dict(PunchLazy=T)),
    "reg_lazy_hold_open": ("reg_hold_open", dict(PunchLazy=T)),
    # The hold through a writer open with punches that may fail.
    "reg_hold_open_punchfail": ("reg_hold_open", dict(PunchFail=T)),
}

# The draft's refresh (no probe after a forward read that found records)
# checked against the draft's own claim only (ViewsNoExcluded, not
# ViewsSound): once a header excludes a commit, no later refresh presents it.
RWEAK = {"reg_asis_refresh_excluded"}
RINV_WEAK = RINV.replace(" ViewsSound ", " ")
# Liveness at smaller bounds.
RLIVE = {"reg_live": dict(NP=2, MaxRec=5, SyncFail=T, Pub="{r1}")}

def rwrite(name, over, spec="Spec", inv=RINV, constraint=None, properties=None):
    c = dict(RBASE, **over)
    lines = ["CONSTANTS"] + [f"    {k} = {v}" for k, v in c.items()]
    lines += [f"SPECIFICATION {spec}", f"INVARIANTS {inv}"]
    if properties:
        lines += [f"PROPERTIES {properties}"]
    if constraint:
        lines += [f"CONSTRAINT {constraint}"]
    lines += ["CHECK_DEADLOCK FALSE", ""]
    open(f"{name}.cfg", "w").write("\n".join(lines))

for n, o in RCONFIGS.items():
    rwrite(n, o)
RASIS["reg_asis_refresh_excluded"] = ("reg_faults", dict(FixRefreshProbe=F, Pub="{}"))
for n, (base, o, *c) in list(RASIS.items()) + list(RMUT.items()):
    rwrite(n, dict(RALL[base], **o), inv=RINV_WEAK if n in RWEAK else RINV,
           constraint=c[0] if c else None)
# The fixed model under the two mutations' constraints: each must pass, so
# the mutation alone gives the counterexample.
for n, m in (("reg_shape_nononce", "reg_mut_nononce"),
             ("reg_shape_hdrafterindex", "reg_mut_hdrafterindex"),
             ("reg_shape_twohop", "reg_probe_onepass")):
    base, o, c = RMUT[m]
    o = {k: v for k, v in o.items() if not k.startswith("Mut") and k != "ProbeOff"}
    rwrite(n, dict(RALL[base], **o), constraint=c)
for n, (base, o, *c) in RPASS_ALT.items():
    rwrite(n, dict(RALL[base], **o), constraint=c[0] if c else None)
for n, o in RLIVE.items():
    rwrite(n, o, spec="FairSpec", properties="OpsEnd")
rwrite("reg_live_nofair", RLIVE["reg_live"], properties="OpsEnd")

# ---------------------------------------------------------------------------
# Round 3: the draft's round 5, tombstones (Tomb) and the one-pass probe on
# head_seq (Probe5).  A tombstone takes a header write, so MaxHdr counts them.
TB = dict(Tomb=T, Probe5=T, FixIPHdr=T)
# Four positions, one record a region (K = 2): the journal's round-5 hand
# trace under ShapeF1 (six head headers, eleven records, one failed commit
# whose tail punch fails).
F1 = dict(NP=4, K=2, MaxRec=11, MaxHdr=6, SyncFail=T, PunchFail=T)
# The view left behind: heads at 0, 1, 2, 0 under ShapeLag.
LAG = dict(NP=4, K=2, MaxRec=7, MaxHdr=4, PunchFail=T)
ONEPASS = '{"own", "pass2", "len2", "idxhdr"}'
RTOMB = {
    # Each must pass.
    "reg_tomb_base": (dict(TB, MaxHdr=5), None),
    "reg_tomb_clean": (dict(TB, Clean=T, MaxHdr=5), None),
    "reg_tomb_f1": (dict(F1, **TB, MaxHdr=10), "ShapeF1"),
    "reg_tomb_lag": (dict(LAG, **TB, MaxHdr=7), "ShapeLag"),
    # reg_probe_nolen2's pattern: one length read, before the pass.
    "reg_tomb_nolen2": (dict(RBASEONLY["reg_twohop"], **TB, MaxHdr=6), "ShapeTwoHop"),
    # An open that finds a change in progress, then two refreshes (§R8.2's
    # in-progress Index check).
    "reg_tomb_ip": (dict(TB, MaxOps=2, MaxHdr=5, SyncFail=T), "ShapeIP"),
    # §R5 step 6 on tombstones: opens only, four positions, cleaning, so the
    # writer frees and reuses regions during an open.
    "reg_tomb_step6": (dict(TB, NP=4, MaxOps=0, Clean=T, MaxHdr=6), None),
    # Failed syncs dropping header and tombstone pages, failed punches.
    "reg_tomb_faults": (dict(TB, SyncFail=T, PageDrop=T, PunchFail=T, MaxRec=5, MaxHdr=5), None),
    # Crashes: a writer open frees by tombstone after any change in progress.
    "reg_tomb_crash": (dict(TB, MaxCrash=1, MaxOpens=1, PowerLoss=T, Markers=T, MaxHdr=5), None),
    "reg_tomb_hold_open": (dict(RCONFIGS["reg_hold_open"], **TB, MaxHdr=6), None),
    # reg_tomb_mut_punchfirst's bounds without the mutation.
    "reg_tomb_clean_drop": (dict(TB, Clean=T, SyncFail=T, PageDrop=T, MaxRec=5, MaxHdr=4), "ShapePF"),
    # head_seq and high_seq across a kill and a writer open, with dropped
    # header pages: can a seq a reader has seen be issued again?
    "reg_tomb_reissue": (dict(TB, NP=2, MaxRec=5, MaxHdr=4, MaxCrash=1, MaxOpens=1,
                              SyncFail=T, PageDrop=T), None),
    # The same, the open only while a change is in progress.
    "reg_tomb_ipdrop": (dict(TB, NP=2, MaxRec=5, MaxHdr=4, MaxCrash=1, MaxOpens=1,
                             SyncFail=T, PageDrop=T), "ShapeIPAny"),
}
# Each fails the invariant expected.txt gives.  The F1 configs check
# ViewsNoExcluded alone, the draft's claim.
RTOMB_FAIL = {
    "reg_f1_twopass": (dict(F1), "ShapeF1"),
    "reg_f1_onepass": (dict(F1, ProbeOff='{"own", "pass2"}'), "ShapeF1"),
    "reg_lag_tailsure": (dict(LAG, TailSure=T, ProbeOff=ONEPASS), "ShapeLag"),
    # Mutations of the tombstone design.
    "reg_tomb_ip_noidx": (dict(TB, MaxOps=2, MaxHdr=5, SyncFail=T, ProbeOff='{"own", "ipidx"}'),
                          "ShapeIP"),
    "reg_tomb_mut_nostep6": (dict(TB, NP=4, MaxOps=0, Clean=T, MaxHdr=6, MutNoStep6=T), None),
    "reg_tomb_mut_nohs": (dict(TB, Clean=T, MaxHdr=6, MutNoHeadSeq=T), None),
    # The hand trace on tombstones without head_seq: a tombstone says nothing.
    "reg_tomb_f1_nohs": (dict(F1, **TB, MaxHdr=10, MutNoHeadSeq=T), "ShapeF1"),
    # The view left behind on tombstones without head_seq.
    "reg_tomb_lag_nohs": (dict(LAG, **TB, MaxHdr=7, MutNoHeadSeq=T), "ShapeLag"),
    # A failed MoveBlobs a plain view took, its cold region freed once the
    # change completes, the tombstone's page dropped and evicted.
    "reg_tomb_mut_punchfirst": (dict(TB, Clean=T, SyncFail=T, PageDrop=T, MaxRec=5, MaxHdr=4,
                                     MutPunchFirst=T), "ShapePF"),
    # The next seq ignoring tombstones, across a kill and a writer open.  No
    # counterexample at the depth reached (stopped by hand); expected.txt
    # gives pass.
    "reg_tomb_mut_seq": (dict(TB, NP=2, MaxRec=5, MaxHdr=4, MaxCrash=1, MaxOpens=1,
                              SyncFail=T, PageDrop=T, MutSeqNoTomb=T), "ShapeIPAny"),
}
RF1WEAK = {"reg_f1_twopass", "reg_f1_onepass", "reg_tomb_f1_nohs"}
# With header pages dropped the draft claims only ViewsNoExcluded and
# ViewsCurrent (§R8.2): reg_tomb_reissue checks every invariant but
# ViewsSound.  The other configs with dropped pages check ViewsSound too.
RWEAK5 = {"reg_tomb_reissue"}
# Round 5's claim that a refresh never presents a view older than a head
# synced before it began (ViewsCurrent) is checked on round 5's probe only:
# round 4's presents the base's log while a later head's change is in
# progress, which ViewsSound allows.
RINV5 = RINV + " ViewsCurrent"
RINV5_WEAK = RINV5.replace(" ViewsSound ", " ")
# The draft's round 5 as written: the in-progress Index alone, without its
# header read again.
RTOMB_FAIL["reg_tomb_asis_iphdr"] = (dict(RTOMB["reg_tomb_crash"][0], FixIPHdr=F), None)
# The draft's round 5 as written with a live writer (no crash): the
# in-progress Index alone, seven records.  reg_tomb_iphdr_live is the same
# with the header read again (must pass).
LIVEIP = dict(RTOMB["reg_tomb_crash"][0], MaxCrash=0, MaxOpens=0, PowerLoss=F, MaxRec=7)
RTOMB["reg_tomb_iphdr_live"] = (dict(LIVEIP), "ShapeIP")
RTOMB_FAIL["reg_tomb_asis_iphdr_live"] = (dict(LIVEIP, FixIPHdr=F), "ShapeIP")
# The same with a dropped header page: an in-progress header evicted.
RTOMB_FAIL["reg_tomb_asis_drophdr"] = (dict(RTOMB["reg_tomb_reissue"][0], FixIPHdr=F), None)
for n, (o, c) in list(RTOMB.items()) + list(RTOMB_FAIL.items()):
    inv = ("TypeOK ViewsNoExcluded" if n in RF1WEAK else RINV5_WEAK if n in RWEAK5
           else RINV5 if o.get("Probe5") == T else RINV)
    rwrite(n, dict(RBASE, **o), inv=inv, constraint=c)

# ---------------------------------------------------------------------------
# Round 4: the draft's round 6 (mixed header reads, §R2.8; the probe's
# byte comparison and the gone checks, §R8.2) and round 7's fix for R1
# (the in-progress header read again after its Index, in its own step).
# RetryIdx (round 8's retry rule and writer open) replaces round 4's
# FixRetrySame, with RetryMove, the model's fix for its failure
# (reg_r6_retry_r8): a live writer's change whose header failed is retried
# at another position too.
TB6 = dict(Tomb=T, Probe5=T, FixIPHdr=F, FixIPHdr2=T, MixedRead=T, Probe6=T, RetryIdx=T,
           RetryMove=T)
# The round-6 review's hazard under ShapeMix: the view's region V = 0, a
# growth position A = 1 past the view's vector, X failed in V and kept by a
# failed tail punch; the writer's next head lands past the probe's length
# read, and the probe reads A while A's tombstone is written.
MIX = dict(NP=3, K=2, MaxRec=5, MaxHdr=4, SyncFail=T, PunchFail=T)
R6 = {
    "reg_r6_mixed": (dict(MIX, **TB6), "ShapeMix"),
    # A change's retry, opens only (RetryIdx with RetryMove), every invariant.
    "reg_r6_retry": (dict(MIX, **TB6, MaxOps=0, MaxHdr=5), None),
    "reg_r6_mixed_step6": (dict(TB6, NP=4, MaxOps=0, Clean=T, MaxHdr=6), None),
}
R6_FAIL = {
    # Round 5's probe on mixed reads: any read that does not check is free.
    "reg_r6_mixed_asis": (dict(MIX, **dict(TB6, Probe6=F)), "ShapeMix"),
    # The narrower rule: read again only where the vector held a header.
    "reg_r6_mut_hdronly": (dict(MIX, **TB6, MutReReadHdrOnly=T), "ShapeMix"),
    # The retry as the draft has it, a new header over the change's own:
    # an open reads it mixed and takes the base, with a commit that the
    # change's synced header excludes.
    "reg_r6_retry_asis": (dict(MIX, **dict(TB6, RetryIdx=F, RetryMove=F), MaxOps=0, MaxHdr=5), None),
    # Round 8's rule as given (RetryIdx alone): a header whose sync failed is
    # made durable by a later sync (a tombstone's), and the retry's new header
    # over it is read mixed.
    "reg_r6_retry_r8": (dict(MIX, **dict(TB6, RetryMove=F), MaxOps=0, MaxHdr=5), None),
}
# The same two, checking ViewsNoExcluded alone: a commit a synced header
# excludes, presented.
R6_FAIL["reg_r6_mixed_asis_excl"] = R6_FAIL["reg_r6_mixed_asis"]
R6_FAIL["reg_r6_mut_hdronly_excl"] = R6_FAIL["reg_r6_mut_hdronly"]
R6EXCL = {"reg_r6_mixed_asis_excl", "reg_r6_mut_hdronly_excl"}
# Round 8's rule as given, checking ViewsSound: its new header over a header
# whose sync failed can be read mixed (round 8 says so), and the view is
# then the one a dropped and evicted header page gives.
R6_FAIL["reg_r6_retry_sound"] = R6_FAIL["reg_r6_retry_r8"]
# The retry configs on the draft's rules check its claims for an open with
# header pages that can be mixed (ViewsNoExcluded, ViewsCurrent);
# reg_r6_retry_sound checks ViewsSound.  reg_r6_retry (RetryMove: no header
# is written over a change's own) checks every invariant.
R6WEAK = {"reg_r6_retry_asis", "reg_r6_retry_r8"}
for n, (o, c) in list(R6.items()) + list(R6_FAIL.items()):
    rwrite(n, dict(RBASE, **o), constraint=c,
           inv="TypeOK ViewsNoExcluded" if n in R6EXCL else RINV5_WEAK if n in R6WEAK else RINV5)

# Round 7's fix for R1 in its own steps (FixIPHdr2, on in TB6): the live
# writer's bounds of reg_tomb_iphdr_live; the header read before the Index
# instead (MutIPHdrFirst).
R7 = {"reg_r7_iphdr_live": (dict(LIVEIP, **TB6), "ShapeIP")}
R7_FAIL = {"reg_r7_iphdr_first": (dict(LIVEIP, **TB6, MutIPHdrFirst=T), "ShapeIP")}
for n, (o, c) in list(R7.items()) + list(R7_FAIL.items()):
    rwrite(n, dict(RBASE, **o), inv=RINV5, constraint=c)

# A seq issued again (§R8.2 step 4's second bullet) under ShapeReissue.
RE6 = dict(NP=2, K=2, MaxRec=5, MaxHdr=5, MaxCrash=1, MaxOpens=1, SyncFail=T, PageDrop=T)
R6B = {
    "reg_r6_reissue": (dict(RE6, **TB6), "ShapeReissue"),
    # Each gone check left out alone.
    "reg_r6_reissue_nogonea": (dict(RE6, **TB6, MutNoGoneA=T), "ShapeReissue"),
    "reg_r6_reissue_nogoneb": (dict(RE6, **TB6, MutNoGoneB=T), "ShapeReissue"),
    # Both left out: round 7's in-progress header re-read alone.
    "reg_r6_reissue_ipre": (dict(RE6, **TB6, MutNoGoneA=T, MutNoGoneB=T), "ShapeReissue"),
    # Round 6's rules without round 7's re-read: (a) and (b), each alone, both.
    "reg_r6_reissue_r6": (dict(RE6, **dict(TB6, FixIPHdr2=F)), "ShapeReissue"),
    "reg_r6_reissue_a": (dict(RE6, **dict(TB6, FixIPHdr2=F), MutNoGoneB=T), "ShapeReissue"),
    "reg_r6_reissue_b": (dict(RE6, **dict(TB6, FixIPHdr2=F), MutNoGoneA=T), "ShapeReissue"),
}
R6B_FAIL = {
    # Both left out and no in-progress header re-read: round 5's step 4.
    "reg_r6_reissue_asis": (dict(RE6, **dict(TB6, FixIPHdr2=F), MutNoGoneA=T, MutNoGoneB=T), "ShapeReissue"),
}
for n, (o, c) in list(R6B.items()) + list(R6B_FAIL.items()):
    rwrite(n, dict(RBASE, **o), inv=RINV5, constraint=c)
# The shape reaches a seq issued again that a view has seen (NoReissueSeen fails).
rwrite("reg_r6_reissue_reach", dict(RBASE, **RE6, **TB6), inv="TypeOK ReissueWitness",
       constraint="ShapeReissue")

# HSBound (round 6's minor finding 1): the open's highest head_seq as a
# bound while its position holds the same value.  Under ShapeHSB the
# open's vector holds a tombstone whose head_seq is a dropped head's seq.
def m(*ds, **kw):
    """Merge dicts left to right, later keys winning."""
    out = {}
    for d in ds + (kw,):
        out.update(d)
    return out
HSB = dict(NP=3, K=2, MaxRec=6, MaxHdr=6, MaxOps=1, SyncFail=T, PageDrop=T)
rwrite("reg_r6_hsb", m(RBASE, HSB, TB6, HSBound=T), inv=RINV5, constraint="ShapeHSB")
rwrite("reg_r6_hsb_reach", m(RBASE, HSB, TB6, HSBound=T), inv="TypeOK BoundWitness",
       constraint="ShapeHSB")
# The bound decides a refresh in reg_r6_hsb's space (it presents where
# without the bound it would open again): expected to fail.
rwrite("reg_r6_hsb_decides", m(RBASE, HSB, TB6, HSBound=T), inv="TypeOK BoundDecidesWitness",
       constraint="ShapeHSB")
# The round-4 review's retry from memory (the change's header written again,
# same seq and nonce, over whatever the page cache holds) under reg_r6_hsb's
# bounds with MaxHdr 4: a view's bound hides the rewritten head.
rwrite("reg_r6_hsb_mem", m(RBASE, HSB, TB6, HSBound=T, RetryIdx=F, RetryMove=F, MutRetrySameMem=T,
                           MaxHdr=4),
       inv=RINV5, constraint="ShapeHSB")
# Round 8's item 17 on reg_r6_hsb's bounds: with the four header writes of
# the review's scratch run (RetryIdx and RetryMove), and with round 8's rule
# alone (six header writes; the draft's claims, not ViewsSound).
rwrite("reg_r6_hsb4", m(RBASE, HSB, TB6, HSBound=T, MaxHdr=4), inv=RINV5, constraint="ShapeHSB")
rwrite("reg_r6_hsb_r8", m(RBASE, HSB, TB6, HSBound=T, RetryMove=F), inv=RINV5_WEAK,
       constraint="ShapeHSB")
# For the model, item 16: a kill and a writer open that issues the bound's
# seq again at another position; the bound with and without its position
# check (the mutation is expected to fail ViewsCurrent).
HSBC = m(HSB, MaxCrash=1, MaxOpens=1)
rwrite("reg_r6_hsb_crash", m(RBASE, HSBC, TB6, HSBound=T), inv=RINV5, constraint="ShapeHSB")
rwrite("reg_r6_hsb_nopos", m(RBASE, HSBC, TB6, HSBound=T, MutHSBNoPos=T), inv=RINV5,
       constraint="ShapeHSB")
# The live writer's bounds with the bound (R1's hole: must still pass).
rwrite("reg_r6_hsb_live", m(RBASE, LIVEIP, TB6, HSBound=T), inv=RINV5, constraint="ShapeIP")

# The headline configs on round 6's and 7's rules (TB6).  Each must pass
# but the two mutations, which must still fail.
RH = {
    "reg_r6_f1": (m(F1, TB6, MaxHdr=10), "ShapeF1", "TypeOK ViewsNoExcluded ViewsCurrent"),
    "reg_r6_crash": (m(RTOMB["reg_tomb_crash"][0], TB6), None, RINV5),
    # reg_tomb_asis_drophdr's bounds (dropped header pages, a kill, a writer open).
    "reg_r6_drophdr": (m(RTOMB_FAIL["reg_tomb_asis_drophdr"][0], TB6), None, RINV5),
}
RH_FAIL = {
    "reg_r6_f1_nohs": (m(F1, TB6, MaxHdr=10, MutNoHeadSeq=T), "ShapeF1", "TypeOK ViewsNoExcluded"),
    "reg_r6_mut_punchfirst": (m(RTOMB_FAIL["reg_tomb_mut_punchfirst"][0], TB6), "ShapePF", RINV5),
}
for n, (o, c, inv) in list(RH.items()) + list(RH_FAIL.items()):
    rwrite(n, m(RBASE, o), inv=inv, constraint=c)
# Part C: reg_tomb_ipdrop on round 6's and 7's rules.
rwrite("reg_r6_ipdrop", m(RBASE, RTOMB["reg_tomb_ipdrop"][0], TB6), inv=RINV5, constraint="ShapeIPAny")
# The writer open round 8 rejects (MutOpenReadBack): a change header whose
# sync failed and whose page was dropped, a kill, and a writer open whose
# sync and read-back find it unchanged; the change completes on a header
# that is not durable, and the writer frees the durable base.
rwrite("reg_r6_orb_drop", m(RBASE, TB6, MutOpenReadBack=T, RetryMove=F, NP=2, K=2, MaxRec=4, MaxHdr=3,
                            MaxCrash=1, MaxOpens=1, SyncFail=T, PageDrop=T, Readers="{}"),
       inv=RINV5)
# Round 8's "For the model" item 17 on reg_hold_open's bounds (a failed
# MoveBlobs, kills, writer opens, a power loss; no readers) with PageDrop:
# round 8's rule (RetryIdx) alone, and with RetryMove.
HOLD8 = m(RTOMB["reg_tomb_hold_open"][0], TB6, PageDrop=T)
rwrite("reg_r6_hold_open_r8", m(RBASE, HOLD8, RetryMove=F), inv=RINV5)
rwrite("reg_r6_hold_open", m(RBASE, HOLD8), inv=RINV5)
# Round 8's Index retry in its own words (IdxSame: the same Index record
# again from memory, its high_seq possibly stale) on the configs where an
# Index sync can fail.
rwrite("reg_r6_retry_idxsame", m(RBASE, R6["reg_r6_retry"][0], IdxSame=T), inv=RINV5)
rwrite("reg_r6_mixed_idxsame", m(RBASE, R6["reg_r6_mixed"][0], IdxSame=T), inv=RINV5,
       constraint="ShapeMix")
rwrite("reg_r6_hsb_idxsame", m(RBASE, HSB, TB6, HSBound=T, IdxSame=T), inv=RINV5,
       constraint="ShapeHSB")
rwrite("reg_r6_reissue_idxsame", m(RBASE, RE6, TB6, IdxSame=T), inv=RINV5,
       constraint="ShapeReissue")
# Coverage: an unshaped Probe5 config with four positions, one record a
# region, so head_seq is exercised outside the hand-made shapes.
rwrite("reg_r6_np4", m(RBASE, TB6, NP=4, K=2, MaxRec=5, MaxHdr=6), inv=RINV5)

# ---------------------------------------------------------------------------
# Round 6: the merged draft's RetryMove (§R6.3, §R6.4 step 1) and "For the
# model" items 17 to 20.
# Item 18, a second move: four positions, failed and dropped syncs, one
# record a region, enough header writes for a change to fail its header
# twice and move twice; a reader opens only while the writer holds a failed
# attempt's position (ShapeMove).  The witness is expected to fail;
# MoveBack "held" (the second retry takes the first held position whatever
# its block holds) is the item's mutation; MoveBack "gone" (only once that
# block reads a tombstone or does not check) its experiment.
MV2 = dict(NP=4, K=2, MaxRec=4, MaxHdr=6, MaxOps=0, SyncFail=T, PageDrop=T)
# reg_r6_move2 checks the draft's claims (ViewsNoExcluded, ViewsCurrent);
# reg_r6_move2_sound checks ViewsSound, which two failed header attempts at
# two positions, each page dropped and evicted, give up (an open misses
# both headers that exclude a failed commit).
rwrite("reg_r6_move2", m(RBASE, MV2, TB6), inv=RINV5_WEAK, constraint="ShapeMove")
rwrite("reg_r6_move2_sound", m(RBASE, MV2, TB6), inv=RINV5, constraint="ShapeMove")
# The same with three record writes (an Index, a commit that fails, the
# completing change's Index), small enough to finish.
rwrite("reg_r6_move2_r3", m(RBASE, MV2, TB6, MaxRec=3), inv=RINV5_WEAK, constraint="ShapeMove")
rwrite("reg_r6_move2_r3_reach", m(RBASE, MV2, TB6, MaxRec=3), inv="TypeOK SecondMoveWitness",
       constraint="ShapeMove")
rwrite("reg_r6_move2_reach", m(RBASE, MV2, TB6), inv="TypeOK SecondMoveWitness",
       constraint="ShapeMove")
rwrite("reg_r6_move2_back", m(RBASE, MV2, TB6, MoveBack='"held"'), inv=RINV5_WEAK,
       constraint="ShapeBack")
# The same checking ViewsSound: a mix of the held header, whose sync failed,
# and the new one (round 8's concession, as in reg_r6_retry_sound).
rwrite("reg_r6_move2_back_sound", m(RBASE, MV2, TB6, MoveBack='"held"'), inv=RINV5,
       constraint="ShapeMove")
# The experiment on reg_r6_move2_r3's bounds, which run to the end.
rwrite("reg_r6_move2_gone", m(RBASE, MV2, TB6, MaxRec=3, MoveBack='"gone"'), inv=RINV5_WEAK,
       constraint="ShapeMove")
# Item 19, the cap: CapN 1, so two failed header attempts stop the writer;
# one writer open completes the change at a fourth position and frees the
# held ones.  Opens only, no dropped pages.  The witness (NoCapDone) is
# expected to fail.
CAP = dict(NP=4, K=2, MaxRec=3, MaxHdr=7, MaxOps=0, SyncFail=T, MaxOpens=1, CapN=1)
rwrite("reg_r6_cap", m(RBASE, CAP, TB6), inv=RINV5)
rwrite("reg_r6_cap_reach", m(RBASE, CAP, TB6), inv="TypeOK CapWitness")
# Item 19's mutation (a held position freed before the change completes)
# on reg_r6_retry's bounds, where round 8's same-position retry fails.
rwrite("reg_r6_retry_freeheld", m(RBASE, R6["reg_r6_retry"][0], MutFreeHeld=T), inv=RINV5_WEAK)
# Item 20, a reissue at a third position: three positions, a kill and a
# writer open, failed and dropped syncs; a reader opens during a change and
# refreshes after the writer open (ShapeReissue3).  With and without gone
# check (b); the witness (a seq issued again at neither the view's base nor
# its in-progress position) is expected to fail.
RE3 = dict(NP=3, K=2, MaxRec=5, MaxHdr=6, MaxCrash=1, MaxOpens=1, SyncFail=T, PageDrop=T)
# These check the draft's claims: with three positions, ViewsSound fails on
# the open by reg_r6_move2_sound's path (two failed header attempts at two
# positions inside the open), which has nothing to do with (b).
rwrite("reg_r6_reissue3", m(RBASE, RE3, TB6), inv=RINV5_WEAK, constraint="ShapeReissue3")
rwrite("reg_r6_reissue3_nogoneb", m(RBASE, RE3, TB6, MutNoGoneB=T), inv=RINV5_WEAK,
       constraint="ShapeReissue3")
rwrite("reg_r6_reissue3_reach", m(RBASE, RE3, TB6), inv="TypeOK ReissueThirdWitness",
       constraint="ShapeReissue3")
# The same at five header writes; both h5 runs were stopped at the 90-minute
# cap at depth 49.
rwrite("reg_r6_reissue3_h5", m(RBASE, RE3, TB6, MaxHdr=5), inv=RINV5_WEAK,
       constraint="ShapeReissue3")
rwrite("reg_r6_reissue3_h5_nogoneb", m(RBASE, RE3, TB6, MaxHdr=5, MutNoGoneB=T), inv=RINV5_WEAK,
       constraint="ShapeReissue3")
rwrite("reg_r6_reissue3_h5_reach", m(RBASE, RE3, TB6, MaxHdr=5), inv="TypeOK ReissueThirdWitness",
       constraint="ShapeReissue3")
# The open's ViewsSound failure, without (b): reg_r6_move2_sound's path.
rwrite("reg_r6_reissue3_sound", m(RBASE, RE3, TB6, MutNoGoneB=T), inv=RINV5,
       constraint="ShapeReissue3")
# ViewsSound with and without (b), the writer frozen during the reader's
# open (ShapeReissue3F), and the witness under that shape.  Without (b),
# ViewsSound fails on a refresh with no seq issued again (a header written
# at a position the probe has passed, and a dropped one evicted before it
# reaches its position), which (b) cannot see; reg_r6_reissue3f, with (b),
# is the control.
rwrite("reg_r6_reissue3f", m(RBASE, RE3, TB6), inv=RINV5, constraint="ShapeReissue3F")
rwrite("reg_r6_reissue3f_nogoneb", m(RBASE, RE3, TB6, MutNoGoneB=T), inv=RINV5,
       constraint="ShapeReissue3F")
rwrite("reg_r6_reissue3f_reach", m(RBASE, RE3, TB6), inv="TypeOK ReissueThirdWitnessF",
       constraint="ShapeReissue3F")
# Item 17's third mutation: on reg_r6_hold_open's bounds, a writer open
# takes the lowest region its catalog does not name, a held cold region
# included (fails WriterReopens; with no readers, the reader invariants
# hold trivially).
rwrite("reg_r6_hold_unnamed", m(RBASE, HOLD8, MutOpenUnnamed=T), inv=RINV5)
# Item 19's mutation (`MutFreeHeld`) on the cap's bounds.
rwrite("reg_r6_cap_freeheld", m(RBASE, CAP, TB6, MutFreeHeld=T), inv=RINV5_WEAK)

# ---------------------------------------------------------------------------
# The journal entry's round 7: Index parts (§R3.1, §R7.1, §R7.2, §R6.4, §R8.2), on round 6's
# rules (TB6).  Parts are off in every config above.  Each config with
# parts checks NoRevived too.  The reader configs are small: an open over
# three positions with mixed reads is the costly part.  The configs
# with Readers = {} (all but reg_p_base, reg_p_refresh, reg_p_drop,
# reg_p_clean_open, reg_p_rewrite_read and the configs on their bounds)
# check the writer's side only (WriterReopens, Durable, PunchSafe, and the passing
# ones HoldKept): the reader invariants hold trivially there.
# Round 8 turns on IdxHold (§R7.2's Index hold for every reference) in
# every config with parts; the passing ones check HoldKept too, the
# mutations not (so each of round 7's reports the invariant it reported
# in round 7).
PINV0 = RINV5 + " NoRevived"
PINV = PINV0 + " HoldKept"
PB = m(TB6, Parts=T, NP=3, K=2, IdxHold=T)
P7 = {
    # Opens only, no faults: a part written, named, its entries dropped,
    # its region freed after a region change.
    "reg_p_base": m(PB, NP=4, MaxOps=0, MaxRec=6, MaxHdr=5),
    # Three slots a region, so an Index in the log (LogIndex) names a part;
    # a refresh reads a part it has not read.
    "reg_p_refresh": m(PB, K=3, MaxOps=1, MaxRec=5, MaxHdr=3),
    # An item of a part dropped, then an Index that marks it dead; opens only.
    "reg_p_drop": m(PB, K=3, MaxOps=0, MaxRec=7, MaxHdr=3),
    # The same with cleaning (moves and carries of a part's items).
    "reg_p_clean_open": m(PB, K=3, MaxOps=0, MaxRec=7, MaxHdr=3, Clean=T),
    # The writer's side.  Failed syncs with dropped pages: a failed Index's
    # parts held (§R7.2), reached by reg_p_faults_reach.  With no reader
    # and no writer open, PunchSafe and HoldKept see parts; HoldKept (round
    # 8) checks the hold of a failed Index: MutNoPartHold on these bounds
    # fails it (a scratch run; no config of its own).
    "reg_p_faults": m(PB, Readers="{}", MaxRec=6, MaxHdr=6, SyncFail=T, PageDrop=T),
    # A kill or power loss, failed syncs, a writer open that adopts a failed
    # Index naming parts (§R12) and keeps its parts (§R6.4).
    "reg_p_crash": m(PB, Readers="{}", MaxRec=6, MaxHdr=6, MaxCrash=1, MaxOpens=1,
                     PowerLoss=T, SyncFail=T),
    # reg_p_crash with dropped pages: faults, a crash and a writer open at once.
    "reg_p_faults_crash": m(PB, Readers="{}", MaxRec=6, MaxHdr=6, MaxCrash=1, MaxOpens=1,
                            PowerLoss=T, SyncFail=T, PageDrop=T),
    # reg_p_crash with the retry of §R6.3 as written (IdxSame): a failed
    # change Index is synced again as the same record, naming the same parts.
    # With IdxSame off, the retry writes a new Index, which names no part
    # written after the failure (PartWrite needs w.n = -1) and can name fewer.
    "reg_p_crash_idxsame": m(PB, Readers="{}", MaxRec=6, MaxHdr=6, MaxCrash=1, MaxOpens=1,
                             PowerLoss=T, SyncFail=T, IdxSame=T),
    # A close whose Index names parts, a writer open after it, Index records
    # in the log.
    "reg_p_close": m(PB, Readers="{}", K=3, MaxRec=8, MaxHdr=6, Closes=T, MaxOpens=1),
    # A close with a kill or power loss and failed syncs: a close's Index
    # naming parts not yet durable, or failed, and adopted.  Smaller than
    # reg_p_close: at its eight records and six headers this passed 3.3
    # million states in nine minutes with its queue still growing.  Seven
    # records, not six: at six, a close's Index can name a part only after
    # the one crash and the one writer open are used, so nothing checks a
    # failed close's hold (reg_p_close_crash_parts shows it is reached at
    # seven, reg_p_mut_noclosehold that it is checked).
    "reg_p_close_crash": m(PB, Readers="{}", K=3, MaxRec=7, MaxHdr=4, Closes=T, MaxOpens=1,
                           MaxCrash=1, PowerLoss=T, SyncFail=T),
    # Cleaning: moved and carried items of a part, a part rewritten (three
    # slots a region, so a part holds two entries and can be partly dead).
    "reg_p_clean": m(PB, Readers="{}", K=3, MaxRec=8, MaxHdr=5, Clean=T),
}
# A witness for each: the state the config is for is reached (each is
# expected to fail).
P7_REACH = {
    "reg_p_base_reach": ("reg_p_base", "NoPartFreed"),
    "reg_p_base_gone": ("reg_p_base", "NoOpenPartGone"),
    "reg_p_refresh_reach": ("reg_p_refresh", "NoRefreshPart"),
    "reg_p_drop_reach": ("reg_p_drop", "NoDeadDrop"),
    "reg_p_clean_open_reach": ("reg_p_clean_open", "NoDeadMove"),
    "reg_p_faults_reach": ("reg_p_faults", "NoHoldBinds"),
    "reg_p_crash_reach": ("reg_p_crash", "NoAdopt"),
    "reg_p_close_reach": ("reg_p_close", "NoOpenKeepsPart"),
    "reg_p_close_crash_reach": ("reg_p_close_crash", "NoAdopt"),
    "reg_p_close_crash_parts": ("reg_p_close_crash", "NoCloseParts"),
    "reg_p_faults_crash_reach": ("reg_p_faults_crash", "NoHoldBinds"),
    "reg_p_crash_idxsame_reach": ("reg_p_crash_idxsame", "NoSameRetry"),
    "reg_p_clean_reach": ("reg_p_clean", "NoDeadMove"),
    "reg_p_clean_rewrite": ("reg_p_clean", "NoRewrite"),
}
# The mutations, each on a passing config's bounds.
P7_MUT = {
    "reg_p_mut_newest": ("reg_p_close", dict(MutPartNewest=T)),
    "reg_p_mut_nosync": ("reg_p_crash", dict(MutPartNoSync=T)),
    "reg_p_mut_nohold": ("reg_p_crash", dict(MutNoPartHold=T)),
    "reg_p_mut_nodead": ("reg_p_drop", dict(MutNoDead=T)),
    "reg_p_mut_keepnoparts": ("reg_p_crash", dict(MutOpenKeepNoParts=T)),
    "reg_p_mut_noclosehold": ("reg_p_close_crash", dict(MutNoCloseHold=T)),
    "reg_p_mut_nohold_faults": ("reg_p_faults_crash", dict(MutNoPartHold=T)),
}
for n, o in P7.items():
    rwrite(n, m(RBASE, o), inv=PINV)
for n, (base, wit) in P7_REACH.items():
    rwrite(n, m(RBASE, P7[base]), inv="TypeOK " + wit)
for n, (base, o) in P7_MUT.items():
    rwrite(n, m(RBASE, P7[base], o), inv=PINV0)

# ---------------------------------------------------------------------------
# The journal entry's round 8: §R7.2's Index hold for inline references
# (IdxHold, on in PB above).  The hold's witness and two of its mutations
# on reg_p_crash's bounds (the third, for a log Index, is
# reg_p_mut_nologhold, below).
rwrite("reg_p_crash_hold", m(RBASE, P7["reg_p_crash"]), inv="TypeOK NoHoldRelease")
# HoldKept meets a failed Index naming another region inline (does a
# failed Index need an inline hold of its own?).
rwrite("reg_p_crash_failinline", m(RBASE, P7["reg_p_crash"]), inv="TypeOK NoFailInline")
rwrite("reg_p_mut_noidxhold", m(RBASE, P7["reg_p_crash"], MutNoIdxHold=T), inv=PINV0)
rwrite("reg_p_mut_opennoidxhold", m(RBASE, P7["reg_p_crash"], MutOpenNoIdxHold=T), inv=PINV0)
# Four positions (§R12's rows "region change: parts and header synced, the
# new Index not" and the next): the base, the in-progress position, the
# parts' cold region, and the position a writer open completes the change
# at.  Five record and five header writes, a kill or power loss, failed
# syncs, one writer open.
NP4 = m(PB, Readers="{}", NP=4, MaxRec=5, MaxHdr=5, MaxCrash=1, MaxOpens=1, PowerLoss=T,
        SyncFail=T)
# reg_p_np4 also checks NoLateCold (the w.hf guard: before any writer
# open, no part in a cold region opened after a failed header attempt is
# named by that change's Index); reg_p_mut_nohf drops the guard.
rwrite("reg_p_np4", m(RBASE, NP4), inv=PINV + " NoLateCold")
rwrite("reg_p_mut_nohf", m(RBASE, NP4, MutNoHfGuard=T), inv=PINV0 + " NoLateCold")
rwrite("reg_p_np4_redo", m(RBASE, NP4), inv="TypeOK NoOpenRedoParts")
rwrite("reg_p_np4_redo_failed", m(RBASE, NP4), inv="TypeOK NoOpenRedoFailed")
# A part rewritten (§R12's row "a part rewritten ..."), then opened: five
# positions (the item's head region, the old part's cold region, the head
# whose Index names the old part, the new part's cold region, the head
# whose Index names the new part), seven records and six headers (the old
# part's region's tombstone the last).  A kill and a writer open, no
# reader; and a reader that opens once, only after the seventh record.
RW = m(PB, NP=5, MaxRec=7, MaxHdr=6, MaxOps=0)
rwrite("reg_p_rewrite_open", m(RBASE, RW, Readers="{}", MaxCrash=1, MaxOpens=1), inv=PINV)
rwrite("reg_p_rewrite_open_reach", m(RBASE, RW, Readers="{}", MaxCrash=1, MaxOpens=1),
       inv="TypeOK NoRewriteOpenFree")
rwrite("reg_p_rewrite_read", m(RBASE, RW), inv=PINV, constraint="ShapeRewrite")
rwrite("reg_p_rewrite_read_reach", m(RBASE, RW), inv="TypeOK NoRewriteReadFree",
       constraint="ShapeRewrite")
# A log Index adding to the live writer's hold: reg_p_clean's kind of run
# (cleaning, no reader, no writer open) at two positions and five slots a
# region, room for an item moved to the cold region, a log Index stating
# it there inline, and its drop, in one base.  reg_p_log_reach: a region
# is kept by the log Index's addition alone; reg_p_mut_nologhold: a log
# Index adds nothing to the hold.
LOG = m(PB, Readers="{}", NP=2, K=5, MaxRec=7, MaxHdr=3, Clean=T)
rwrite("reg_p_log", m(RBASE, LOG), inv=PINV)
rwrite("reg_p_log_reach", m(RBASE, LOG), inv="TypeOK NoLogHoldBinds")
rwrite("reg_p_mut_nologhold", m(RBASE, LOG, MutNoLogHold=T), inv=PINV0)

# ---------------------------------------------------------------------------
# The left region's tail punch issued after the change, not in Switch's
# step (TailLate): the writer issues it after the next full sync (§R7.3),
# which can come after more commits into the new head and reader steps.
# The configs that exercise Switch and punches, with it; reg_late_p_crash
# is reg_p_crash's (parts, tombstones, retries, the Index hold).
# reg_late_reach is a witness: a reader busy while a commit is in the new
# head and the tail punch, still queued, has records to remove.
LATE = {
    "reg_late_base": RCONFIGS["reg_base"],
    "reg_late_base_punchfail": RCONFIGS["reg_base_punchfail"],
    "reg_late_lazy_crash": dict(RCONFIGS["reg_crash"], PunchLazy=T),
    # Failed commits and markers past prev_end: a tail with records in it.
    "reg_late_faults": RCONFIGS["reg_faults"],
}
for n, o in LATE.items():
    rwrite(n, dict(o, TailLate=T))
rwrite("reg_late_reach", dict(RCONFIGS["reg_faults"], TailLate=T), inv="TypeOK NoLateTail")
rwrite("reg_late_p_crash", m(RBASE, P7["reg_p_crash"], TailLate=T), inv=PINV)

# A late punch against a reader under the code's rules (tombstones, the
# probes, mixed reads, the retries, failed syncs), with ViewsCurrent; and
# its witness that a queued punch removes a record.  In reg_late_base and
# reg_late_base_punchfail no commit fails and there are no markers, so the
# tail is empty there.
LATE_CODE = dict(RCONFIGS["reg_base"], Tomb=T, Probe5=T, FixIPHdr2=T, MixedRead=T,
                 Probe6=T, RetryIdx=T, RetryMove=T, IdxSame=T, SyncFail=T,
                 K=2, MaxRec=4, MaxHdr=4, TailLate=T)
rwrite("reg_late_code", LATE_CODE, inv=RINV + " ViewsCurrent")
rwrite("reg_late_code_reach", LATE_CODE, inv="TypeOK NoTailCut")
