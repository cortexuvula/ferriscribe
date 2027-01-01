// @vitest-environment jsdom
// Real store + frontier + ledger + API adapter; only native invoke is replaced.
import { beforeEach, afterEach, it, expect, vi } from 'vitest';
const h=vi.hoisted(()=>({ invoke:vi.fn(), selected:{id:'11111111-1111-4111-8111-111111111111',soap_note:'coherently displayed clinician text',metadata:null} }));
vi.mock('@tauri-apps/api/core',()=>({invoke:(...a:unknown[])=>h.invoke(...a)}));
vi.mock('@tauri-apps/api/event',()=>({listen:vi.fn(async()=>()=>{})}));
vi.mock('./recordings.svelte',()=>({recordings:{get selectedRecording(){return h.selected;}},selectRecording:vi.fn(async()=>{})}));
vi.mock('../api/logging',()=>({log:{warn:vi.fn(),debug:vi.fn(),info:vi.fn(),error:vi.fn()}}));
import {generatedDrafts} from './generatedDrafts.svelte';
import {editorFrontier} from './editorFrontier';
import {editLedger} from './editLedger.svelte';
import {CONTENT_FIELDS} from '../api/editOperations';
const draft={draftId:'d',jobId:'j',recordingId:'11111111-1111-4111-8111-111111111111',field:'soap_note',source:'db',lifecycleState:'unapplied',observedTargetGeneration:'4'} as any;
function adopt(generation:string){editorFrontier.adoptIdentity({recordingId:'11111111-1111-4111-8111-111111111111',incarnation:'22222222-2222-4222-8222-222222222222',appEpoch:'33333333-3333-4333-8333-333333333333',sessionId:'44444444-4444-4444-8444-444444444444',generations:Object.fromEntries(CONTENT_FIELDS.map(f=>[f,generation])) as any});}
beforeEach(async()=>{
 vi.clearAllMocks();editLedger.resetForTests();editorFrontier.resetForTests();generatedDrafts.resetForTests();
 h.invoke.mockImplementation(async(cmd:string)=>{if(cmd==='begin_edit_session')return {appEpoch:'33333333-3333-4333-8333-333333333333',sessionId:'44444444-4444-4444-8444-444444444444'};if(cmd==='list_generated_drafts')return [draft];if(cmd==='get_edit_content_identities')return {recordingId:draft.recordingId,incarnation:'22222222-2222-4222-8222-222222222222',appEpoch:'33333333-3333-4333-8333-333333333333',sessionId:'44444444-4444-4444-8444-444444444444',generations:Object.fromEntries(CONTENT_FIELDS.map(f=>[f,'4']))};if(cmd==='apply_generated_draft')return {status:'conflict',currentGeneration:'5'};throw new Error('unexpected '+cmd);});
 await editLedger.ensureSession();
});
afterEach(()=>{editorFrontier.resetForTests();editLedger.resetForTests();});
it('R6 real no-adopted identity cannot inspect or Apply using draft observation',async()=>{
 expect((generatedDrafts as any).inspect?.(draft) ?? null).toBeNull();await generatedDrafts.apply(draft);
 expect(h.invoke.mock.calls.filter(c=>c[0]==='apply_generated_draft')).toHaveLength(0);
});
it('R6 actual API wire replays exact inspected tuple after lost ACK despite newer adoption',async()=>{
 adopt('9007199254740993');(generatedDrafts as any).inspect?.(draft);
 let committed:any;let calls=0;
 h.invoke.mockImplementation(async(cmd:string,args:any)=>{
  if(cmd==='list_generated_drafts')return [draft];
  if(cmd!=='apply_generated_draft')throw new Error('unexpected '+cmd);
  calls++;if(calls===1){committed=structuredClone(args.request);throw new Error('committed, transport ACK lost');}
  expect(args.request).toEqual(committed);return {status:'replayed',operationId:committed.operationId,resultGeneration:'9007199254740994'};
 });
 await generatedDrafts.apply(draft);adopt('9007199254740995');await generatedDrafts.apply(draft);
 const sent=h.invoke.mock.calls.filter(c=>c[0]==='apply_generated_draft').map(c=>(c[1] as any).request);
 expect(sent[1]).toEqual(sent[0]);
 expect(calls).toBe(2);expect(committed).toEqual({draftId:'d',expectedRecordingId:'11111111-1111-4111-8111-111111111111',expectedIncarnation:'22222222-2222-4222-8222-222222222222',expectedField:'soap_note',expectedGeneration:'9007199254740993',operationId:expect.any(String)});
});
it('R6 real unsaved ledger input refuses inspection before registration/debounce',async()=>{
 adopt('3');expect(editLedger.acceptInput({recordingId:'11111111-1111-4111-8111-111111111111',incarnation:'22222222-2222-4222-8222-222222222222',field:'soap_note'},'unregistered clinician input')).toBeGreaterThan(0);
 expect((generatedDrafts as any).inspect?.(draft) ?? null).toBeNull();await generatedDrafts.apply(draft);
 expect(h.invoke.mock.calls.filter(c=>c[0]==='apply_generated_draft')).toHaveLength(0);
});
it('discarding a preservation_failed retry draft invokes discard_retry_generated_draft and leaves shutdown frontier clean',async()=>{
 adopt('3');
 const retryDraft={...draft,draftId:'',jobId:'55555555-5555-4555-8555-555555555555',source:'retry_memory' as const,lifecycleState:'preservation_failed' as const};
 let retryPresent=true;
 h.invoke.mockImplementation(async(cmd:string,args?:unknown)=>{
  if(cmd==='list_generated_drafts')return retryPresent?[retryDraft]:[];
  if(cmd==='discard_retry_generated_draft'){expect(args).toEqual({request:{jobId:retryDraft.jobId}});retryPresent=false;return true;}
  if(cmd==='acknowledge_edit_frontier')return;
  throw new Error('unexpected '+cmd);
 });
 await generatedDrafts.load();
 expect(generatedDrafts.reviewable).toHaveLength(1);
 expect(await generatedDrafts.discardRetry(retryDraft)).toBe(true);
 expect(generatedDrafts.reviewable).toHaveLength(0);
 // Immediate quit freeze + acknowledge settles cleanly with zero unsettled work.
 editLedger.freeze('quit-after-discard');
 await expect(editLedger.acknowledgeFrozen('quit-after-discard')).resolves.toBeUndefined();
 expect(h.invoke).toHaveBeenCalledWith('acknowledge_edit_frontier',{attempt:'quit-after-discard'});
 editLedger.resume('quit-after-discard');
});
