import re,subprocess,sys
SR=sys.argv[1]; T=['clang-19','--target=x86_64-unknown-freebsd16.0','--sysroot='+SR]
H={'old':'old/atrium-gpu-amd/atrium_gpu_amd_abi.h','new':'new/atrium-gpu-amd/atrium_gpu_amd_abi.h'}
R={}
for k,h in H.items():
    src=f'#include <sys/types.h>\n#include "{h}"\n'
    m=subprocess.run(T+['-dM','-E','-xc','-'],input=src,capture_output=True,text=True,check=True).stdout
    names=re.findall(r'^#define (ATRIUM_\w+)[ \t]+\S',m,re.M)
    alltext=open(h).read()+(open('new/include/atrium/gpu_abi_v3.h').read() if k=='new' else '')
    structs=sorted(set(re.findall(r'^struct (atrium_\w+) \{',alltext,re.M)))
    # constants: compile to a table of initialisers, dropping what is no integer
    vals={}
    for attempt in range(60):
        c=src+''.join(f'const unsigned long long V_{n}=(unsigned long long)({n});\n' for n in names)
        r=subprocess.run(T+['-S','-emit-llvm','-o','-','-xc','-w','-'],input=c,capture_output=True,text=True)
        if r.returncode==0: break
        bad=set()
        for l in re.findall(r'<stdin>:(\d+):\d+: error',r.stderr): 
            mm=re.search(r'V_(\w+)=',c.split('\n')[int(l)-1]); 
            if mm: bad.add(mm.group(1))
        assert bad,r.stderr[:500]
        names=[n for n in names if n not in bad]
    vals=dict(re.findall(r'@V_(\w+) = .*?constant i64 (-?\d+)',r.stdout))
    c=src+''.join(f'struct {s} x_{s};\n' for s in structs)
    d=subprocess.run(T+['-fsyntax-only','-Xclang','-fdump-record-layouts-complete','-xc','-'],input=c,capture_output=True,text=True,check=True).stdout
    lay={}
    for b in d.split('*** Dumping AST Record Layout')[1:]:
        mm=re.search(r'0 \| struct (atrium_\w+)\n(.*?\[sizeof=\d+.*?\])',b,re.S)
        if mm: lay[mm.group(1)]=re.sub(r'\s+',' ',mm.group(2))
    R[k]=(vals,lay); print(k,len(vals),'constants',len(lay),'structs')
ov,ol=R['old'];nv,nl=R['new']
print('structs gone:',[s for s in ol if s not in nl]); 
for s in ol:
    if s in nl and ol[s]!=nl[s]: print('STRUCT DIFFERS',s,'\n  old',ol[s],'\n  new',nl[s])
print('constants gone:',[n for n in ov if n not in nv])
for n in ov:
    if n in nv and ov[n]!=nv[n]: print('VALUE DIFFERS',n,ov[n],nv[n])
print('same ioctls:',sum(1 for n in ov if 'IOC' in n and nv.get(n)==ov[n]),'of',sum(1 for n in ov if 'IOC' in n))
print('new ioctls:',[n for n in nv if 'IOC_' in n and n not in ov])
import pickle; pickle.dump(R,open('r.pkl','wb'))
