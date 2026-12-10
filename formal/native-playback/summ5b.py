import re,sys,os,collections
d=sys.argv[1]; batch=sys.argv[2]
mod={l.split()[1]:l.split()[0] for l in open(batch) if l.strip()}
out=open(os.path.join(d,'summary.tsv'),'w'); out.write('name\tmodule\tresult\tgenerated\tdistinct\tdepth\tfinished\n')
agg=collections.Counter(); tot=collections.defaultdict(lambda:[0,0,0])
for n,m in mod.items():
    t=open(os.path.join(d,n+'.log')).read()
    if 'No error has been found' in t: r='P'
    elif 'is a tautology' in t: r='P(vacuous)'
    else:
        mm=re.search(r'Invariant (\w+) is violated|Temporal propert\w* (\w+) (?:was|were) violated',t)
        r='V' if mm else 'ERROR'
    g=re.findall(r'(\d+) states generated, (\d+) distinct states found',t)
    gen,dis=(g[-1] if g else ('',''))
    dp=re.search(r'depth of the complete state graph search is (\d+)',t)
    fin=t.count('Finished in')
    out.write(f"{n}\t{m}\t{r}\t{gen}\t{dis}\t{dp.group(1) if dp else ''}\t{fin}\n")
    chk=n.split('__')[-1]
    agg[(m,chk,r)]+=1
    if gen: tot[m][0]+=int(gen); tot[m][1]+=int(dis); tot[m][2]=max(tot[m][2],int(dp.group(1)) if dp else 0)
for k in sorted(agg): print(*k,agg[k],sep='\t')
for m,v in tot.items(): print('TOTAL',m,'gen',v[0],'distinct',v[1],'maxdepth',v[2],sep='\t')
