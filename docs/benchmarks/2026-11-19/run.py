"""Run sequentially; pause other test gateways; always restore running state."""
import json,os,pathlib,random,resource,subprocess,time
ROOT=pathlib.Path(__file__).resolve().parent
os.chdir(ROOT)
TARGETS={'ogr-refresh':19111,'bifrost':19102,'litellm':19103,'agentgateway':19104,'obot':19105,'higress':19106,'direct':19090}
CONCURRENCY=[1,16,64,256,512,1024]
def cmd(*args,**kw):return subprocess.check_output(args,text=True,**kw)
def cg(name):
    if name=='direct': name='mock'
    cid=cmd('docker','inspect','-f','{{.Id}}','gwbench-'+name).strip()
    paths=list(pathlib.Path('/sys/fs/cgroup').glob('system.slice/docker-'+cid+'.scope'))
    if not paths:return {}
    p=paths[0];d={}
    for file in ['cpu.stat','memory.current','memory.peak','memory.events']:
        try:d[file]=p.joinpath(file).read_text()
        except OSError:pass
    return d
def select(name):
    for n in TARGETS:
        if n=='direct':continue
        paused=cmd('docker','inspect','-f','{{.State.Paused}}','gwbench-'+n).strip()=='true'
        if n==name and paused:cmd('docker','unpause','gwbench-'+n)
        if n!=name and not paused:cmd('docker','pause','gwbench-'+n)
def load(name,scenario,c,duration,rep):
    path='/api/llm-proxy/v1/chat/completions' if name=='obot' else '/v1/chat/completions'
    args=['taskset','-c','16-23','./bench','-name',name,'-url',f'http://127.0.0.1:{TARGETS[name]}{path}','-model','openai/gpt-4o-mini','-scenario',scenario,'-c',str(c),'-duration',duration,'-rep',str(rep)]
    start=cg(name);ru=resource.getrusage(resource.RUSAGE_CHILDREN);t=time.monotonic()
    env=dict(os.environ,GOMAXPROCS='8')
    result=json.loads(cmd(*args,env=env,timeout=120))
    end=cg(name);ru2=resource.getrusage(resource.RUSAGE_CHILDREN)
    result.update(cgroup_before=start,cgroup_after=end,client_cpu_seconds=ru2.ru_utime+ru2.ru_stime-ru.ru_utime-ru.ru_stime,wall_seconds=time.monotonic()-t,loadavg=os.getloadavg())
    return result
def save(file,result):
    with open(file,'a') as f:f.write(json.dumps(result)+'\n')
    print(json.dumps({k:result[k] for k in ['name','scenario','concurrency','repeat','success_rps','error_rate']}),flush=True)
def main():
    if pathlib.Path('results/runs.jsonl').exists():
        raise RuntimeError('Archive existing results before starting a new benchmark; refusing to mix runs.')
    # No failed startup measurements are included in the main data file.
    try:
        for n in TARGETS:
            select(n)
            for s in ['instant','delay50','stream']:
                r=load(n,s,1,'1s',-1);save('results/preflight.jsonl',r)
                if r['error_rate']!=0 or r['upstream_requests']!=r['total']:raise RuntimeError(f'preflight failed: {n} {s} {r["errors"]}')
        randomizer=random.Random(20261115)
        for rep in [1,2]:
            for scenario in ['instant','delay50','stream']:
                for c in CONCURRENCY:
                    names=list(TARGETS);randomizer.shuffle(names)
                    for name in names:
                        select(name)
                        save('results/warmup.jsonl',load(name,scenario,min(c,64),'1s',rep))
                        save('results/runs.jsonl',load(name,scenario,c,'5s',rep))
        # Validate peak throughput under a longer interval, and streaming at max offered concurrency.
        rows=[json.loads(x) for x in pathlib.Path('results/runs.jsonl').read_text().splitlines()]
        for name in TARGETS:
            select(name)
            candidates=[x for x in rows if x['name']==name and x['scenario']=='instant' and x['error_rate']<.001]
            best=max(CONCURRENCY,key=lambda c:sum(x['success_rps'] for x in candidates if x['concurrency']==c))
            save('results/sustained.jsonl',load(name,'instant',best,'30s',3))
            save('results/sustained.jsonl',load(name,'stream',1024,'15s',3))
        pathlib.Path('results/COMPLETE').write_text(time.strftime('%Y-%m-%dT%H:%M:%SZ',time.gmtime()))
    finally:
        for n in TARGETS:
            if n!='direct':subprocess.run(['docker','unpause','gwbench-'+n],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
if __name__=='__main__':main()
