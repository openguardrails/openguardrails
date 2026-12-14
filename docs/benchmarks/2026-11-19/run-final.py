"""README benchmark: 8 gateways + direct, 3 interleaved rounds. Per target per
round: instant c=64 30 s and SSE c=1024 15 s, each after a 1 s warmup."""
import json,os,pathlib,random,resource,subprocess,time,run
run.TARGETS.pop('higress',None)
run.TARGETS.update({'ogr':19101,'higress226':19112,'portkey-configured':19113})
NAMES=['ogr-refresh','agentgateway','higress226','bifrost','portkey-configured','obot','litellm','direct']
OUT=pathlib.Path('results-final');OUT.mkdir(exist_ok=True)
assert not (OUT/'runs.jsonl').exists()
def load(n,scenario,c,dur,rep,file):
    path='/api/llm-proxy/v1/chat/completions' if n=='obot' else '/v1/chat/completions'
    a=run.cg(n);t=time.monotonic()
    r=json.loads(subprocess.check_output(['taskset','-c','16-23','./benchttft/bench-ttft','-name',n,'-url',f'http://127.0.0.1:{run.TARGETS[n]}{path}','-model','openai/gpt-4o-mini','-scenario',scenario,'-c',str(c),'-duration',dur,'-rep',str(rep)],text=True,env=dict(os.environ,GOMAXPROCS='8'),timeout=180))
    r.update(cgroup_before=a,cgroup_after=run.cg(n),wall_seconds=time.monotonic()-t,loadavg=os.getloadavg())
    with open(OUT/file,'a') as f:f.write(json.dumps(r)+'\n')
    if file=='runs.jsonl':print(n,scenario,rep,round(r['success_rps']),round(r['error_rate'],4),flush=True)
    return r
try:
    run.cmd('docker','pause','gwbench-higress')
    for n in NAMES:
        run.select(n)
        for s in ['instant','stream']:
            r=load(n,s,1,'1s',-1,'preflight.jsonl')
            assert r['error_rate']==0 and r['upstream_requests']==r['total'],(n,s,r['errors'])
    rng=random.Random(20261120)
    for rep in [1,2,3]:
        order=list(NAMES);rng.shuffle(order)
        for n in order:
            run.select(n)
            load(n,'instant',64,'1s',rep,'warmup.jsonl');load(n,'instant',64,'30s',rep,'runs.jsonl')
            load(n,'stream',64,'1s',rep,'warmup.jsonl');load(n,'stream',1024,'15s',rep,'runs.jsonl')
    (OUT/'COMPLETE').write_text(time.strftime('%Y-%m-%dT%H:%M:%SZ',time.gmtime()))
finally:
    for n in list(run.TARGETS)+['higress']:
        if n!='direct':subprocess.run(['docker','unpause','gwbench-'+n],capture_output=True)
