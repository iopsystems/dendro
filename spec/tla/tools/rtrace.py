"""Summarise a TLC counterexample from Regions.tla: one line per state.

Usage: python3 -I rtrace.py tlc-output.log

Each region prints as h:s1,s2,... (header id, then record ids; . is 0).
"""
import re
import sys

def states(text):
    blocks = re.split(r"\nState (\d+): ", text)
    for i in range(1, len(blocks), 2):
        num = blocks[i]
        body = blocks[i + 1]
        head, _, rest = body.partition("\n")
        cut = re.search(r"\n\n", rest)
        if cut:
            rest = rest[: cut.start()]
        vars_ = {}
        for m in re.finditer(r"^/\\ (\w+) = (.*?)(?=^/\\ |\Z)", rest, re.S | re.M):
            vars_[m.group(1)] = " ".join(m.group(2).split())
        yield num, head.strip(), vars_

def regions(v, n):
    # ( 0 :> (0 :> 1 @@ 1 :> 1 @@ ...) @@ 1 :> (...) )
    rows = re.findall(r"\d+ :> \(([^()]*)\)", v)
    out = []
    for r in rows[: int(n or len(rows))]:
        xs = [x.split(":>")[1].strip() for x in r.split("@@")]
        xs = ["." if x == "0" else x for x in xs]
        out.append(xs[0] + ":" + ",".join(xs[1:]))
    return " | ".join(out)

def field(v, name):
    m = re.search(r"\b%s \|-> (\"[^\"]*\"|-?\d+|TRUE|FALSE)" % name, v or "")
    return m.group(1).strip('"') if m else "?"

def fn(v, name):
    m = re.search(r"\b%s \|-> (\([^)]*\))" % name, v or "")
    return re.sub(r"\d+ :> ", "", m.group(1)).replace(" @@ ", ",") if m else "?"

# Round 4's mixed reads: the header write in progress (hw, when the
# variable exists and is not empty) and the reader's vectors, in which a
# mixed read is -h.
def extra(v, rd):
    out = ""
    if v.get("hw") not in (None, "<<>>"):
        out += f" hw={v.get('hw')}"
    if "hw" in v:
        out += (f" vec={fn(rd, 'vec')} vec2={fn(rd, 'vec2')}"
                f" view.vec={fn(v.get('view'), 'vec')}")
    return out

def main():
    text = open(sys.argv[1]).read()
    for num, head, v in states(text):
        action = re.sub(r" line .*", "", head).strip("<>")
        w = v.get("w", "")
        rd = v.get("rd", "")
        print(f"{num:>3} {action:<14} n={v.get('nreg')} [{regions(v.get('cells', ''), v.get('nreg'))}]"
              f" durable=[{regions(v.get('dcells', ''), v.get('dnreg'))}]"
              f" w={field(w, 'pc')}@{field(w, 'p')}k{field(w, 'k')}"
              f"{' ab' if field(w, 'ab') == 'TRUE' else ''} rd={field(rd, 'pc')}/{field(rd, 'op')}"
              f" rres={v.get('rres')} rbad={v.get('rbad')}{extra(v, rd)}")

main()
