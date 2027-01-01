import sys,random
# pw76.py COST CORECOST NOISE BUSY DIR SEED: made-up logs of light.sh's sixteen arms.
random.seed(int(sys.argv[6])); co_,cc,nz,busy=map(float,sys.argv[1:5]); d=sys.argv[5]
arms=[]; t=1000
for o in "0xy 1ab 2ba 8yx 3ab 4ba 5ab 9xy".split():
    for x in o[1:]: arms.append((x,o[0],t,t+150,random.gauss(0,nz)+(co_ if x=='b' else 0),cc if x=='b' else 0)); t+=165
MX=65532610987; p=MX-3e9; c=MX-1e9; T=990.0; L=open(d+'/log','w'); L.write(f'# max {MX} {MX}\n'); C=open(d+'/cpu','w'); loud=False; n=0
while T<t+10:
    if n%240==0: loud=random.random()<busy
    a=next((a for a in arms if a[2]<=T<a[3]),None); co=max(0,(1.5 if loud else .3)+random.gauss(0,.05))+(a[5] if a else 0); un=20+1.0*(co-.3)+random.gauss(0,.4)+(a[4] if a else 0)
    p+=(co+un)*.25e6; c+=co*.25e6; L.write(f'{T:.6f} {int(p)%(MX+1)} {int(c)%(MX+1)}\n'); T+=.25; n+=1
    if n%4==0: C.write(f'{T:.3f} {1.6 if loud else .3:.3f} 0.100\n')
    if n%40==0: C.write(f'# {T:.3f} '+('kvcc[12] 1.20, ' if loud else '')+'gnome-shell[5] 0.05\n')
open(d+'/next.txt','w').write(''.join(f'ARM q {a[0]} {a[1]} {a[2]} {a[3]} gfxoff_ms 1 allows 1 wakes 1 pg_found 0\n' for a in arms))
open(d+'/clock','w').write(f'1000.0 1000 1000.2\n{t+1}.0 {t+1} {t+1}.2\n')
