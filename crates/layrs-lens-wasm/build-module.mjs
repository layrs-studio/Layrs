import { spawnSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { fileURLToPath } from 'node:url';
const root=fileURLToPath(new URL('../../',import.meta.url));
// The guest is pinned by its bytes: it keeps Cargo's default release profile, whatever the workspace sets.
const env={...process.env,CARGO_PROFILE_RELEASE_LTO:'false',CARGO_PROFILE_RELEASE_CODEGEN_UNITS:'16'};
const result=spawnSync('cargo',['build','-p','layrs-lens-wasm','--target','wasm32-unknown-unknown','--release'],{cwd:root,env,stdio:'inherit'});
if(result.status!==0)process.exit(result.status??1);
const bytes=readFileSync(new URL('../../target/wasm32-unknown-unknown/release/layrs_lens_wasm.wasm',import.meta.url));
const directory=new URL('../layrs-weave/wasm/',import.meta.url);mkdirSync(directory,{recursive:true});
writeFileSync(new URL('native-lenses-v1.wasm',directory),bytes);
writeFileSync(new URL('native-lenses-v1.sha256',directory),createHash('sha256').update(bytes).digest('hex')+'\n');
