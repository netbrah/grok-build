import re,glob,os
out=[]
for f in sorted(glob.glob('logs/*.log')):
    s=open(f).read(); n=os.path.basename(f)[:-4]
    if 'violated' in s: r='V'
    elif 'Deadlock reached' in s: r='D'
    elif 'Model checking completed. No error has been found' in s: r='P'
    else: r='ERR'
    m=re.findall(r'(\d+) states generated, (\d+) distinct states found',s)
    g,d=m[-1] if m else ('?','?')
    dp=re.findall(r'depth of the complete state graph search is (\d+)',s)
    tl=len(re.findall(r'^State \d+:',s,re.M))
    out.append((n,r,g,d,dp[-1] if dp else (str(tl) if tl else '?'),'Finished in' in s))
open('summary.tsv','w').write('name\tresult\tgenerated\tdistinct\tdepth_or_trace\tfinished\n'+''.join('\t'.join(map(str,o))+'\n' for o in out))
