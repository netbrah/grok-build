#!/usr/bin/env python3
"""One line per state of a CipherSwitch counterexample. item = own/mint, +ct = ciphertext, * = pre (existed at last model change)."""
import re, sys
def short(s):
    items = re.findall(r'\[own \|-> "(\w+)", mint \|-> "(\w+)", ct \|-> (\w+), pre \|-> (\w+)', s)
    return " ".join(f"{o}/{m}{'+ct' if c == 'TRUE' else ''}{'*' if p == 'TRUE' else ''}" for o, m, c, p in items)
for path in sys.argv[1:]:
    log = open(path).read()
    print(path.split("/")[-1])
    for blk in re.split(r'\nState \d+: ', log)[1:]:
        blk = blk.split("\n\n")[0]
        act = re.match(r'<(\w+)', blk); act = act.group(1) if act else "Init"
        v = dict(re.findall(r'/\\ (\w+) = (.*?)(?=\s*/\\ \w+ = |\Z)', " ".join(blk.split("\n")[1:]), re.S))
        print(f"  {act:9} cur={v['cur'].strip(chr(34))} ep={v['epoch'].strip(chr(34))} hist=[{short(v['hist'])}] wire=[{short(v['wire'])}]")
