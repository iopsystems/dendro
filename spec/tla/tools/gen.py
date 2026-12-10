"""Write the TLC configs for V6.tla. Run from spec/tla: python3 -I tools/gen.py"""
BASE = dict(Variant='"d16"', N=10, MaxId=6, Chunk=4, Salts="{1}", DistinctSalts="FALSE",
            Readers="{r1}", Pub="{}", MaxOps=1, MaxCrash=0, MaxOpens=0,
            PowerLoss="FALSE", SyncFail="FALSE", TruncFail="FALSE", ExtendFail="FALSE",
            Markers="FALSE", MutNoPunchHeld="FALSE", MutNoStep6="FALSE",
            MutNoNumberCheck="FALSE", FixSecondIndex="FALSE", FixNoIndexError="FALSE",
            FixCapped="FALSE", FixLenRepeat="FALSE")
INV = "TypeOK NoCorrupt ViewsSound WriterReopens Durable PunchSafe QuietOpen ClosedIsLog"
T, F = "TRUE", "FALSE"
CONFIGS = {
    # The branches as they are: each stops at its first counterexample.
    "main_asis": dict(Variant='"main"'),
    "d16_asis": dict(),
    # With the candidate fixes for findings 1 and 2, to look past them.
    "main_readers": dict(Variant='"main"', Readers="{r1, r2}", Pub="{r2}", Markers=T,
                         FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    "d16_readers": dict(Readers="{r1, r2}", Pub="{r2}", Markers=T,
                        FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    "main_faults": dict(Variant='"main"', SyncFail=T, TruncFail=T, Markers=T, Pub="{r1}",
                        FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    # ExtendFail is off: d16_fullvolume_faults has it on.
    "d16_faults": dict(SyncFail=T, TruncFail=T, Markers=T, Pub="{r1}",
                       FixSecondIndex=T, FixNoIndexError=T, FixCapped=T, FixLenRepeat=T),
    # Markers off: with them on, finding 5 (a power loss keeps the commit
    # after a sync marker and loses the marker) is the first counterexample,
    # in the *_crash_markers configs.
    "main_crash": dict(Variant='"main"', MaxCrash=1, MaxOpens=1, PowerLoss=T,
                       Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T,
                       FixCapped=T, FixLenRepeat=T),
    "d16_crash": dict(MaxCrash=1, MaxOpens=1, PowerLoss=T, Pub="{r1}",
                      Salts="{1, 2}", DistinctSalts=T, FixSecondIndex=T, FixNoIndexError=T,
                      FixCapped=T, FixLenRepeat=T),
    "main_crash_markers": dict(Variant='"main"', MaxCrash=1, MaxOpens=1, PowerLoss=T,
                               Markers=T, Pub="{r1}", FixSecondIndex=T,
                               FixNoIndexError=T, FixCapped=T),
    "d16_crash_markers": dict(MaxCrash=1, MaxOpens=1, PowerLoss=T, Markers=T, Pub="{r1}",
                              Salts="{1, 2}", DistinctSalts=T, FixSecondIndex=T,
                              FixNoIndexError=T, FixCapped=T),
    # Finding 4: failed syncs on a full volume (about 40 minutes to the trace).
    "d16_fullvolume_faults": dict(SyncFail=T, TruncFail=T, ExtendFail=T, Markers=T,
                                  Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T,
                                  FixCapped=T),
    "d16_fullvolume": dict(ExtendFail=T, FixSecondIndex=T, FixNoIndexError=T, FixLenRepeat=T),
    "d16_reopen": dict(MaxCrash=1, MaxOpens=1, Salts="{1, 2}", DistinctSalts=T,
                       FixSecondIndex=T, FixNoIndexError=T, FixLenRepeat=T),
    "d16_close": dict(MaxCrash=1, MaxOpens=1, Salts="{1, 2}", Markers=T, MaxOps=2,
                      FixSecondIndex=T, FixNoIndexError=T, FixLenRepeat=T),
}
# Finding 4's paths (the length returns to a value a reader read): the
# configs above without FixLenRepeat.
F4 = {"f4_main_faults": "main_faults", "f4_d16_faults": "d16_faults",
      "f4_d16_reopen": "d16_reopen", "f4_d16_close": "d16_fullvolume"}
MUTANTS = {
    "mut_nostep6_main": ("main_asis", dict(MutNoStep6=T, FixNoIndexError=T)),
    "mut_nostep6_d16": ("d16_asis", dict(MutNoStep6=T, FixSecondIndex=T, FixNoIndexError=T)),
    "mut_nopunchheld_fullvolume": ("d16_fullvolume", dict(MutNoPunchHeld=T)),
    "mut_nopunchheld_reopen": ("d16_reopen", dict(MutNoPunchHeld=T)),
    "mut_nonumbercheck_faults": ("d16_faults", dict(MutNoNumberCheck=T)),
    "mut_nonumbercheck_crash": ("d16_crash", dict(MutNoNumberCheck=T)),
}

# Liveness, at smaller bounds: TLC checks temporal properties on the whole
# state graph, which costs far more than invariants.
LIVE = {
    "main_live": dict(Variant='"main"', N=8, MaxId=4, MaxOps=2, SyncFail=T, Markers=T,
                      Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T, FixCapped=T),
    "d16_live": dict(N=8, MaxId=4, MaxOps=2, SyncFail=T, ExtendFail=T, Markers=T,
                     Pub="{r1}", FixSecondIndex=T, FixNoIndexError=T, FixCapped=T),
}

def write(name, over, live=False):
    c = dict(BASE, **over)
    lines = ["CONSTANTS"] + [f"    {k} = {v}" for k, v in c.items()]
    if live:
        lines += ["SPECIFICATION FairSpec", f"INVARIANTS {INV}",
                  "PROPERTIES OpsEnd CloseEnds", "CHECK_DEADLOCK FALSE", ""]
    else:
        lines += ["SPECIFICATION Spec", f"INVARIANTS {INV}", "CHECK_DEADLOCK FALSE", ""]
    open(f"{name}.cfg", "w").write("\n".join(lines))

for n, o in CONFIGS.items():
    write(n, o)
for n, base in F4.items():
    write(n, dict(CONFIGS[base], FixLenRepeat=F))
for n, (base, o) in MUTANTS.items():
    write(n, dict(CONFIGS[base], **o))
for n, o in LIVE.items():
    write(n, o, live=True)
