#!/usr/bin/env python3
"""compact view of a CipherSwitch TLC counterexample: action, cur, epoch, errs, hist, wire.
item = own/mint[+ct][p=pre][n=neut][s=sown], wire item marks riding ciphertext with +ct."""
import re, sys
txt = open(sys.argv[1]).read()
states = re.split(r'\nState (\d+): ', txt)[1:]
def items(blob):
    out = []
    for rec in re.findall(r'\[([^\]]*)\]', blob):
        f = dict(re.findall(r'(\w+) \|-> ("?[\w]+"?)', rec))
        g = lambda k: f.get(k, '').strip('"')
        s = f"{g('own')}/{g('mint')}" + ("+ct" if g('ct') == 'TRUE' else "") + ("p" if g('pre') == 'TRUE' else "") \
            + ("n" if g('neut') == 'TRUE' else "") + (f" s={g('sown')}" if 'sown' in f else "")
        out.append(s)
    return "[" + ", ".join(out) + "]"
for i in range(0, len(states), 2):
    n, body = states[i], states[i+1]
    act = body.split('\n', 1)[0].split(' line')[0].strip('<>')
    v = {}
    for k in ["cur", "epoch", "errs", "lastAct"]:
        m = re.search(rf'/\\ {k} = ("?[\w]+"?)', body); v[k] = m.group(1).strip('"') if m else '?'
    h = re.search(r'/\\ hist = (.*?)(?=\n/\\ |\n\n|\Z)', body, re.S); w = re.search(r'/\\ wire = (.*?)(?=\n/\\ |\n\n|\Z)', body, re.S)
    print(f"s{n} {act:10} cur={v['cur']} ep={v['epoch']} errs={v['errs']} hist={items(h.group(1)) if h else '?'} wire={items(w.group(1)) if w else '?'}")
