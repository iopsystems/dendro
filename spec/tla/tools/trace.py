"""Summarise a TLC counterexample from V6.tla: one line per state.

Usage: python3 -I trace.py tlc-output.log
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

def cells(v):
    items = re.findall(r"<<(\d+), (\d+)>>", v)
    return " ".join("." if a == "0" else f"{a}:{b}" for a, b in items)

def main():
    text = open(sys.argv[1]).read()
    for num, head, v in states(text):
        action = re.sub(r" line .*", "", head).strip("<>")
        c = cells(v.get("cells", ""))
        print(f"{num:>3} {action:<16} len={v.get('len')} [{c}] wpc={v.get('wpc')} "
              f"wend={v.get('wend')} held={v.get('wheld')} rpc={v.get('rpc')} rres={v.get('rres')}")

main()
