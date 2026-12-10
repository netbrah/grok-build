import pathlib,sys
mode=sys.argv[1]
p=pathlib.Path('crates/codegen/xai-grok-shell/src/session/storage/jsonl/mod.rs'); t=p.read_text()
new="std::fs::read(&chat).map_err(|_| NativeUnavailable::StaleHistory)?;"
if mode=="all":   # EL's harness: str.replace of every match (kp_wedge_mutants.py:8)
    old="            let before = read_before()?;\n"; n=t.count(old); t=t.replace(old,"            let before = "+new+"\n")
else:             # the compound arm only
    old="\n            let before = read_before()?;\n"; n=t.count(old); assert n==1,n; t=t.replace(old,"\n            let before = "+new+"\n")
p.write_text(t); print("M50",mode,"sites",n)
