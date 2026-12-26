// Offline integration against a trusted AIOStreams checkout (revision in README).
const assert = require('node:assert/strict');
const { DatabaseSync } = require('node:sqlite');
const { readFileSync, readdirSync } = require('node:fs');
const { join, dirname, normalize } = require('node:path');
const ts = require('typescript');
const root = join(process.argv[2], 'packages/core/src');
const sqlite = new DatabaseSync(':memory:');
const db = {
  tx: async fn => fn(db),
  query: ({text,params}) => sqlite.prepare(text).all(...params),
  exec: ({text,params}) => ({rowCount:sqlite.prepare(text).run(...params).changes}),
};
// No network, canonical metadata service, live sessions, scheduling or airing data.
const modules = {
  'db/db': {getDb:()=>db},
  'config/index': {config:{watchState:{echoWindowSeconds:60,minResumePercent:2}}},
  'utils/profiles': {OWNER_ID:''},
  'utils/id-parser': {IdParser:{parse:()=>null}},
  'logging/logger': {createLogger:()=>console},
  'watch-state/canonical': {matchKeysFor:async()=>new Map()},
  'watch-state/local-provider': {playedThrough:(p,d)=>p>=0.9*d},
  'db/repositories/watch-air-times': {WatchAirTimeRepository:{replace:async()=>{}}},
};
const included = new Set(['db/sql','db/repositories/watch-state','watch-state/types',
  'watch-state/lookup','watch-state/handoff/pull','db/migrations/0028_watch_state']);
function load(id) {
  if (modules[id]) return modules[id];
  if (!included.has(id)) return {};
  const exports = modules[id] = {};
  let source = readFileSync(join(root,id+'.ts'),'utf8');
  if (id.endsWith('/pull')) source += '\nexport { PlaybackStateSchema, importState };';
  const js = ts.transpileModule(source,{compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2022}}).outputText;
  const local = spec => spec.startsWith('.') ? load(normalize(join(dirname(id),spec)).replace(/\.js$/,'')) : require(spec);
  new Function('require','exports',js)(local,exports);
  return exports;
}
sqlite.exec('CREATE TABLE users(uuid TEXT PRIMARY KEY);');
sqlite.exec(load('db/migrations/0028_watch_state').WATCH_STATE_DDL.sqlite);
const migrations=join(root,'db/migrations');
for(const name of readdirSync(migrations).sort().filter(n=>n.includes('watch_state'))){
  const sql=readFileSync(join(migrations,name),'utf8');
  for(const [stmt] of sql.matchAll(/ALTER TABLE watch_state ADD COLUMN [^;]+;/g)){
    sqlite.exec(stmt.replace('${ine}','').replace('${big}','INTEGER').replace('${real}','REAL'));
  }
}
const { WatchStateRepository:repo }=load('db/repositories/watch-state');
const { PlaybackStateSchema,importState }=load('watch-state/handoff/pull');
async function verify(){
  const lines=readFileSync(0,'utf8').split('\n').filter(l=>/^(fixture|transition) /.test(l));
  assert.equal(lines.length,6);
  let now=Date.now();
  for(const line of lines){
    const [kind,label,json]=line.split(' ');
    const uuid=kind==='fixture'?label:'transition';
    sqlite.prepare('INSERT OR IGNORE INTO users VALUES (?)').run(uuid);
    const payload=PlaybackStateSchema.parse(JSON.parse(json));
    const sink={uuid,id:uuid,profile:''};
    await importState(sink,payload,now+=1000);
    const [counts]=await repo.historyCounts(uuid);
    const fav=sqlite.prepare('SELECT base_id FROM watch_state WHERE uuid=? AND favorite=1').all(uuid);
    assert.deepEqual(fav.map(r=>r.base_id),[label==='after'?'tt789':'tt123']);
    assert.equal(counts.favorites,1);
    assert.equal(counts.episodes,label==='before'?2:1);
    assert.equal(counts.inProgress,kind==='fixture'?1:0);
    const ratings=sqlite.prepare('SELECT rating FROM watch_state WHERE uuid=? AND rating IS NOT NULL').all(uuid);
    assert.equal(ratings.length,label==='after'?0:1);
    console.log(label, fav[0].base_id, counts.episodes, counts.inProgress, ratings.length);
  }
}
verify().catch(err=>{console.error(err);process.exitCode=1});
