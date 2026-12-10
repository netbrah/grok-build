#!/usr/bin/env python3
"""fndiff.py REPO FILE REGEX SHA... : extract fn body (by indentation) at each sha, compare to the first sha."""
import subprocess, sys, re
repo, file, rx = sys.argv[1:4]; shas = sys.argv[4:]
def show(sha):
    return subprocess.run(["git","-C",repo,"show",f"{sha}:{file}"],capture_output=True,text=True).stdout.splitlines()
def ext(lines):
    for i,l in enumerate(lines):
        if re.search(rx,l):
            ind=len(l)-len(l.lstrip())
            body=[l]
            for m in lines[i+1:]:
                body.append(m)
                if m.strip()=="}" and len(m)-len(m.lstrip())==ind: break
            return i+1, body
    return None, None
base=None
for s in shas:
    ln,b=ext(show(s))
    if b is None: print(f"{s}: NOT FOUND"); continue
    if base is None: base=b; print(f"{s}: line {ln}, {len(b)} lines (baseline)"); continue
    import difflib
    d=[x for x in difflib.unified_diff(base,b,lineterm="",n=0) if not x.startswith(('---','+++','@@'))]
    print(f"{s}: line {ln}, {len(b)} lines, {'IDENTICAL' if not d else str(len(d))+' changed lines vs baseline'}")
    for x in d[:int(__import__('os').environ.get('SHOW','0'))]: print("    ",x[:150])
