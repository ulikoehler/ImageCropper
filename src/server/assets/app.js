// ImageCropper web client (minimal Canvas2D implementation over the WS
// protocol). The WebGPU/wasm client replaces this; the protocol is the same.
"use strict";

const EV_EVENT=0x01, EV_THUMB=0x02, EV_THUMB_BATCH=0x03, EV_PONG=0x06;
const CL_HELLO=0x10, CL_WANT=0x11, CL_VIEWPORT=0x12, CL_FOCUS=0x13,
      CL_ACTION=0x14, CL_CREDIT=0x15, CL_PAUSE=0x16, CL_RESUME=0x17,
      CL_PING=0x18, CL_BAD_PREVIEW=0x1a;
const BK_MANIFEST=0x20, BK_FULL_HEAD=0x22, BK_FULL_CHUNK=0x21,
      BK_GET_MANIFEST=0x28, BK_GET_FULL=0x29;

function frame(type, reqId, payload, flags=0) {
  const b=new Uint8Array(13+payload.length), v=new DataView(b.buffer);
  b[0]=type; v.setUint32(1,reqId,true); v.setUint32(5,flags,true);
  v.setUint32(9,payload.length,true); b.set(payload,13); return b;
}
function unframe(buf) {
  const v=new DataView(buf), b=new Uint8Array(buf);
  return {type:b[0], reqId:v.getUint32(1,true), flags:v.getUint32(5,true),
          len:v.getUint32(9,true), payload:b.subarray(13)};
}
const u32s=(...n)=>{const b=new Uint8Array(4*n.length),v=new DataView(b.buffer);
  n.forEach((x,i)=>v.setUint32(4*i,x,true)); return b};
const str=(s)=>new TextEncoder().encode(s);
const token=new URLSearchParams(location.search).get("token")||"";

const canvas=document.getElementById("c"), ctx=canvas.getContext("2d");
const topEl=document.getElementById("top"), statusEl=document.getElementById("status"),
      helpEl=document.getElementById("help");
helpEl.textContent="scroll: wheel · zoom: +/- · width: w/W · select: click/ctrl/shift · delete: Del · move: m · fullscreen: f (toggle, ←/→) · crop: c";

let manifest=null, items=[], thumbs=new Map(), pending=new Map();
let scanning=false, scanErrs=[], reloading=false;
let tileH=180, zoom=1.0, scrollY=0, selected=new Set(), focus=0, anchor=0;
let creditBudget=8*1024*1024;

function connect(path){ return new Promise((res,rej)=>{
  const ws=new WebSocket(`ws://${location.host}${path}?token=${encodeURIComponent(token)}`);
  ws.binaryType="arraybuffer";
  // A stalled upgrade (server mid-restart, proxy swallowing the response)
  // must surface as a failure, not hang boot() on a silent "0 images" page.
  const to=setTimeout(()=>rej(new Error("connect timeout")),10000);
  ws.onopen=()=>{clearTimeout(to);res(ws)};
  ws.onerror=()=>{clearTimeout(to);rej(new Error("refused"))};
  ws.onclose=()=>{clearTimeout(to);rej(new Error("closed during connect"))};
});
}

// /bulk request router: GET_MANIFEST + GET_FULL replies share the socket,
// correlated by req_id.
let bulkWs=null;
const bulkReqs=new Map(); let bulkReqId=0x100;
const BULK_TIMEOUT=120000, BULK_TRIES=3;
function bulkRequest(type,payload){
  const reqId=bulkReqId++;
  return new Promise((res,rej)=>{
    // A lost/slow response must not hang boot()/refreshManifest forever —
    // but under load a reply can legitimately take a while, so the request
    // is retried before it is allowed to fail.
    const req={parts:[],head:null,res,rej,tries:0,to:0,
      arm(){req.to=setTimeout(()=>{
        if(++req.tries<BULK_TRIES){
          // Drop any partial reply — a late first response must not mix
          // chunks with the retried one.
          req.parts=[];req.head=null;req.arm();
          bulkWs.send(frame(type,reqId,payload))}
        else if(bulkReqs.delete(reqId))rej(new Error("bulk timeout"));
      },BULK_TIMEOUT)}};
    bulkReqs.set(reqId,req);req.arm();
    bulkWs.send(frame(type,reqId,payload));
  });
}
function onBulk(f){
  const req=bulkReqs.get(f.reqId); if(!req)return;
  if(f.type===BK_FULL_HEAD){
    const v=new DataView(f.payload.buffer,f.payload.byteOffset);
    req.head={w:v.getUint32(8,true),h:v.getUint32(12,true),fmt:v.getUint8(16),
      // Produce-failure replies append the reason after the 25-byte head.
      reason:f.payload.length>25?new TextDecoder().decode(f.payload.subarray(25)):""};
    return;
  }
  req.parts.push(f.payload);
  if(f.flags&1){
    clearTimeout(req.to);
    bulkReqs.delete(f.reqId);
    const all=new Uint8Array(req.parts.reduce((s,p)=>s+p.length,0));let o=0;
    for(const p of req.parts){all.set(p,o);o+=p.length}
    req.res({head:req.head,body:all});
  }
}

// Thumbs are keyed by positional id — a resync renumbers everything.
// Key them by content (dir+name+sig) so unchanged images survive a
// resync instead of being refetched.
function snapshotThumbs(){
  const m=new Map(), loose=new Map();
  if(manifest&&manifest.dirs)for(let i=0;i<items.length;i++){
    const it=items[i],b=thumbs.get(i);
    if(it&&b){m.set(`${manifest.dirs[it.dir_index]}|${it.name}|${it.sig}`,b);
      loose.set(`${manifest.dirs[it.dir_index]}|${it.name}`,b);}
  }
  return {m,loose};
}
function restoreThumbs(snap){
  for(let i=0;i<items.length;i++){
    const it=items[i];
    if(!it||it.removed)continue;
    const dk=`${manifest.dirs[it.dir_index]}|${it.name}`;
    const b=snap.m.get(`${dk}|${it.sig}`)||snap.loose.get(dk);
    if(b){thumbs.set(i,b);
      // Loose (sig-changed) hit: keep the pixels, refresh the bytes.
      if(!snap.m.has(`${dk}|${it.sig}`))pending.set(i,Date.now());}
  }
}

// Selection is user intent — it must survive every manifest update,
// including resyncs that renumber all ids. Track it by content key
// (dir+name+sig), the same identity that preserves thumbnails.
const itemKey=i=>{
  const it=items[i];
  return (it&&manifest&&manifest.dirs)?`${manifest.dirs[it.dir_index]}|${it.name}|${it.sig}`:null;
};
function snapshotSelection(){
  const s=new Set();
  for(const i of selected){const k=itemKey(i);if(k)s.add(k)}
  return s;
}
function restoreSelection(snap){
  selected=new Set();
  if(!snap||!snap.size)return;
  for(let i=0;i<items.length;i++){
    const it=items[i];
    if(!it||it.removed)continue;
    const it2=items[i],dk=`${manifest.dirs[it2.dir_index]}|${it2.name}`;
    if(snap.has(itemKey(i))||snap.has(dk))selected.add(i);
  }
}
// Focus/anchor follow their content across renumbering; fall back to the
// nearest live index when the item is gone.
function restoreIndex(key,fallback){
  if(key)for(let i=0;i<items.length;i++){
    const it=items[i];
    if(!it||it.removed)continue;
    const dk=`${manifest.dirs[it.dir_index]}|${it.name}`;
    if(itemKey(i)===key||dk===key)return i;
  }
  const f=Math.min(Math.max(fallback,0),Math.max(items.length-1,0));
  for(let i=f;i<items.length;i++)if(items[i]&&!items[i].removed)return i;
  for(let i=f-1;i>=0;i--)if(items[i]&&!items[i].removed)return i;
  return 0;
}

async function refreshManifest(){
  const snap=snapshotThumbs();
  const sel=snapshotSelection(), focKey=itemKey(focus), ancKey=itemKey(anchor),
        focIdx=focus, ancIdx=anchor;
  const {body}=await bulkRequest(BK_GET_MANIFEST,u32s(1,0));
  manifest=JSON.parse(new TextDecoder().decode(body));
  mouseSelect=manifest.mouse_select||"sequence";
  items=manifest.items;
  thumbs.clear();pending.clear();icStats.thumbClears++;decRetry.clear();srvErrs.clear();screenFail.clear();
  restoreThumbs(snap);
  // Selection/focus survive the update: ids may have been renumbered.
  restoreSelection(sel);
  focus=restoreIndex(focKey,focIdx);anchor=restoreIndex(ancKey,ancIdx);
  scanning=false;
  // Completions may have been lost on the way — the re-pulled manifest is
  // now authoritative, so stale pending counters must not linger.
  pendingActions.clear();
  screenBmp=null;screenIdx=-1;
  manifestResynced=true;cropSync();
  layoutDirty=true;scheduleDraw();
}

// ids are positional (items[id]); tombstoned entries keep their slot.
// Patches arriving while the initial manifest is still in flight are
// queued — applying them against null throws and permanently loses items.
let pendingPatches=[];
function applyPatch(p){
  if(!manifest){pendingPatches.push(p);return}
  if(p.resync){
    icStats.resyncs++;icStats.lastResyncAt=Date.now();
    manifestResynced=true;
    const snap=snapshotThumbs();
    const sel=snapshotSelection(), focKey=itemKey(focus), ancKey=itemKey(anchor),
          focIdx=focus, ancIdx=anchor;
    items=[];manifest.dirs=[];thumbs.clear();pending.clear();
    icStats.thumbClears++;
    scanning=false;
    screenBmp=null;screenIdx=-1;decRetry.clear();srvErrs.clear();screenFail.clear();
    manifest.dirs=(p.dirs_added||[]).slice();
    (p.upsert||[]).forEach(it=>{items[it.id]=it});
    (p.remove||[]).forEach(id=>{if(items[id])items[id].removed=true;thumbs.delete(id)});
    manifest.version=p.version;
    restoreThumbs(snap);icStats.restored=thumbs.size;
    // Every id was reassigned — selection/focus are re-anchored by content
    // so the user's chosen images stay chosen.
    restoreSelection(sel);
    focus=restoreIndex(focKey,focIdx);anchor=restoreIndex(ancKey,ancIdx);
    layoutDirty=true;cropSync();scheduleDraw();
    return;
  }
  (p.dirs_added||[]).forEach(d=>manifest.dirs.push(d));
  (p.upsert||[]).forEach(it=>{items[it.id]=it});
  (p.remove||[]).forEach(id=>{
    if(items[id])items[id].removed=true;
    thumbs.delete(id);
    // A tombstoned item cannot stay selected (ids are stable here, but a
    // removed image must leave the user's set).
    selected.delete(id);
  });
  manifest.version=p.version;
  layoutDirty=true;cropSync();scheduleDraw();
}

async function boot(){
  statusEl.textContent="connecting…";
  const bulk=await connect("/bulk"), data=await connect("/data");
  bulkWs=bulk;dataWs=data;
  bulk.onmessage=e=>onBulk(unframe(e.data));
  bulk.onclose=()=>{
    // Dead socket → pending bulkRequests would hang forever otherwise.
    for(const r of bulkReqs.values())r.rej(new Error("bulk socket closed"));
    bulkReqs.clear();
    reloading=true;
    statusEl.textContent="bulk connection closed — reloading…";
    setTimeout(()=>location.reload(),1500);};

  // /data: hello then handle thumbs+events. onclose must be armed before
  // the first await below — a mid-boot death is otherwise invisible.
  data.onmessage=e=>onData(unframe(e.data));
  data.onclose=()=>{reloading=true;
    statusEl.textContent="connection closed — reloading…";
    setTimeout(()=>location.reload(),1500);};
  data.send(frame(CL_HELLO,0,str(JSON.stringify({token,manifest_version:0}))));

  // /bulk: manifest (chunked)
  statusEl.textContent="loading manifest…";
  const {body}=await bulkRequest(BK_GET_MANIFEST,u32s(1,0));
  manifest=JSON.parse(new TextDecoder().decode(body));
  mouseSelect=manifest.mouse_select||"sequence";
  items=manifest.items;
  // Patches that raced the manifest pull apply now, in order.
  pendingPatches.forEach(applyPatch);pendingPatches=[];
  statusEl.textContent="";
  if(manifest.mode==="Crop")enterCrop({all:true});
  else{layoutDirty=true; draw()}

  // credits: keep the push pipeline fed
  const grant=()=>{if(data.readyState===1){
    data.send(frame(CL_CREDIT,0,(()=>{const b=new Uint8Array(8),
      v=new DataView(b.buffer);v.setBigUint64(0,BigInt(creditBudget),true);return b})()));}};
  grant(); setInterval(grant, 500);
}

const thumbReqs=[];
// N virtual want-workers: keep up to WANT_WORKERS chunked CL_WANT requests
// in flight so thumb delivery never stalls on one round-trip. A worker slot
// is freed when its whole chunk arrived, or after WANT_TIMEOUT — a request
// the server could not serve (deleted/moved item) must not retire a slot
// permanently.
const WANT_WORKERS=6, WANT_CHUNK=8, WANT_TIMEOUT=65000;
// A requested thumbnail that never arrives is retried: drop it from
// `pending` so the next draw() renews the request. Preview generation on
// a slow mount legitimately takes tens of seconds — the server answers
// within 60 s — so renew at 45 s, not sooner.
const PENDING_TIMEOUT=45000;
// A dispatched action the server never acknowledges is retried by the user
// (the socket must be dead). Once the server acks the enqueue the op is in
// its queue and is finished even across a restart — so a queued delete is
// never timed out here, however slow the filesystem is.
const ACTION_ACK_TIMEOUT=30000;
let wantQ=[], wantCtr=0;
const wantSlots=new Map();   // reqId -> {left:Set(ids), at:ms}
function pumpWants(){
  while(wantSlots.size<WANT_WORKERS&&wantQ.length&&dataWs&&dataWs.readyState===1){
    const chunk=wantQ.splice(0,WANT_CHUNK);
    icStats.wantSent+=chunk.length;
    const reqId=++wantCtr;
    const b=new Uint8Array(2+4*chunk.length),v=new DataView(b.buffer);
    v.setUint16(0,chunk.length,true);
    chunk.forEach((id,i)=>v.setUint32(2+4*i,id,true));
    dataWs.send(frame(CL_WANT,reqId,b));
    wantSlots.set(reqId,{left:new Set(chunk),at:Date.now()});
  }
}
// Housekeeping: retire stalled want slots, retry lost thumbnails, and fail
// pending actions the server never acknowledged.
setInterval(()=>{
  const now=Date.now();
  let dirty=false;
  for(const [reqId,s] of wantSlots)
    if(now-s.at>WANT_TIMEOUT){wantSlots.delete(reqId);dirty=true}
  for(const [id,at] of pending)
    if(now-at>PENDING_TIMEOUT){pending.delete(id);dirty=true}
  for(const [tag,a] of pendingActions)
    if(!a.queued&&now-a.at>ACTION_ACK_TIMEOUT){
      pendingActions.delete(tag);
      // The dispatch never reached the server: bring its tiles back so the
      // user can retry instead of looking at holes.
      for(const i of a.ids||[])if(items[i]&&items[i].removed)items[i].removed=false;
      statusEl.textContent=`${a.kind} was not acknowledged — try again`;
      dirty=true;
    }
  if(dirty){pumpWants()}
  // Always redraw: draw() re-evaluates which visible tiles still lack a
  // thumbnail and re-queues them. This is the self-healing loop that keeps
  // a blank viewport from staying blank after lost/dropped pushes.
  scheduleDraw();
},1000);
// Decode worker pool: createImageBitmap on the main thread shares
// scheduling with draw()/events — under a batch flood that's the real
// thumb-rate cap. ImageBitmap transfers back at zero cost, so JPEGs
// decode off-thread and only finished bitmaps cross back.
const DEC_WORKERS=4;
const decPool=[];
try{
  const decSrc='onmessage=e=>{const{id,b}=e.data;createImageBitmap(b).then(bmp=>postMessage({id,bmp},[bmp]),err=>postMessage({id,bmp:null,err:String(err)}))}';
  const decUrl=URL.createObjectURL(new Blob([decSrc],{type:"text/javascript"}));
  for(let i=0;i<DEC_WORKERS;i++){
    const w=new Worker(decUrl);
    w.onmessage=e=>{const{id,bmp,err}=e.data;onDecoded(id,bmp,err)};
    w.onerror=()=>{};
    decPool.push(w);
  }
}catch(e){/* Worker/createImageBitmap unavailable → main-thread fallback */}
let decRR=0;
function decodeThumb(id,jpeg){
  if(decPool.length){
    const wi=decRR=(decRR+1)%decPool.length,w=decPool[wi];
    decJobs.set(id,{w:wi,at:Date.now()});
    w.postMessage({id,b:jpeg});   // Blob clones by reference — no copy
  }else{
    decJobs.set(id,{w:-1,at:Date.now()});
    createImageBitmap(jpeg).then(bmp=>onDecoded(id,bmp),
      err=>onDecoded(id,null,String(err)));
  }
}
// Decode-failure backoff: without it a rejected createImageBitmap clears
// `pending`, the next draw() re-wants the id, and the whole visible set
// retries at frame rate — thousands of wasted server hits per second.
// Exponential, capped at 60 s; cleared on success/resync (new bytes may
// decode fine) and removed on the resync path entirely.
const decRetry=new Map();   // id -> {n, next:ms}
// Server-reported produce failures (`thumb-error` events): same backoff
// treatment as decode failures — the tile shows the red mark and is
// re-wanted on a timer — plus a persistent count for the status bar.
// Cleared on resync like decRetry.
const srvErrs=new Map();    // id -> reason string
function onDecoded(id,bmp,err){
  decJobs.delete(id);
  if(bmp){
    icStats.thumbOk++;thumbs.set(id,bmp);decRetry.delete(id);srvErrs.delete(id);
    // With no manifest dims, the bitmap's aspect is the fallback — and the
    // layout was computed before this thumb existed. Without a re-layout
    // the tile keeps its square placeholder geometry and the image is
    // drawn stretched into it.
    const it=items[id];
    if(it&&!(it.w>0&&it.h>0))layoutDirty=true;
  }
  else{
    icStats.decFail++;icStats.decErr=String(err||"");
    pending.delete(id);
    const r=decRetry.get(id)||{n:0,next:0};
    r.n++;
    r.next=Date.now()+Math.min(60000,250*(1<<Math.min(r.n,8)));
    decRetry.set(id,r);
    // Tell the server the cached preview is presumed corrupt — it drops
    // the persisted file, regenerates, and pushes fresh bytes. The
    // server-side cooldown absorbs repeat reports for one file.
    const it=items[id];
    if(it&&!it.removed&&dataWs&&dataWs.readyState===1){
      const b=new Uint8Array(12),v=new DataView(b.buffer);
      v.setUint32(0,id,true);
      v.setBigUint64(4,BigInt(it.sig||"0"),true);
      dataWs.send(frame(CL_BAD_PREVIEW,0,b));
      icStats.badSent=(icStats.badSent||0)+1;
    }
  }
  scheduleDraw();
}

function onThumb(id,sig,jpeg,reqId){
  pending.delete(id);
  // Free the want-worker slot that asked for this id (sweep pushes carry
  // req_id 0 and free nothing).
  const slot=wantSlots.get(reqId);
  if(slot){slot.left.delete(id);if(!slot.left.size){wantSlots.delete(reqId);pumpWants();}}
  const it=items[id];
  // Drop pushes for a known item whose content no longer matches —
  // the id was reassigned mid-flight, tombstoned, or the file changed.
  // Unknown ids (manifest still loading) are kept: ids are positional
  // from that same manifest, and resyncs clear thumbs anyway.
  // A dropped frame must still trigger a redraw: the tile is missing and
  // `pending` was just cleared, so the next draw re-requests it. Without
  // this the page can go idle on a viewport full of blank tiles.
  if(it&&it.removed){icStats.thumbDrop++;scheduleDraw();return}
  if(it&&sig!=="0"&&it.sig!==sig){
    // Server and client disagree on this file's signature. The push comes
    // from the authoritative manifest, so adopt its sig and keep the
    // thumbnail. Dropping it instead leaves the tile permanently missing:
    // the client re-wants it forever while the server serves identical
    // bytes. (No manifest re-pull here — that clears thumbnails/screen
    // state and would make unrelated updates destructive.)
    icStats.thumbResig=(icStats.thumbResig||0)+1;
    it.sig=sig;
  }
  if(sig!=="0"&&thumbs.has(id)){icStats.thumbDup++;scheduleDraw();return}   // exact duplicate
  decodeThumb(id,jpeg);
}

function onData(f){
  icStats.frames[f.type]=(icStats.frames[f.type]||0)+1;
  icStats.lastFrameAt=Date.now();icStats.lastFrameType=f.type;
  if(f.type===EV_THUMB){
    icStats.thumbRecv++;
    const v=new DataView(f.payload.buffer,f.payload.byteOffset);
    // Raw payload magic — no Blob involved, so this can't fail the way
    // createImageBitmap does. FF D8 = valid JPEG SOI; anything else means
    // the server pushed corrupt bytes (→ badMagic, CL_BAD_PREVIEW regen).
    const jb=f.payload.subarray(12,20);
    icStats.lastThumbMagic=[...jb];
    if(jb.length<2||jb[0]!==0xFF||jb[1]!==0xD8)icStats.badMagic=(icStats.badMagic||0)+1;
    onThumb(v.getUint32(0,true),v.getBigUint64(4,true).toString(),
      new Blob([f.payload.subarray(12)],{type:"image/jpeg"}),f.reqId);
  } else if(f.type===EV_THUMB_BATCH){
    // One WS message, N thumbnails: [u16 count][u32 id,u64 sig,u32 len,
    // jpeg]×N. One Blob backing the whole frame — each thumb decodes off
    // a lazy slice (zero copies) and all N createImageBitmap calls run in
    // parallel instead of trickling one-per-message.
    const buf=f.payload.buffer,base=f.payload.byteOffset;
    const v=new DataView(buf,base);
    const n=v.getUint16(0,true);
    icStats.thumbRecv+=n;icStats.batchRecv++;
    const blob=new Blob([f.payload],{type:"application/octet-stream"});
    let off=2;
    for(let i=0;i<n;i++){
      const id=v.getUint32(off,true),sig=v.getBigUint64(off+4,true).toString();
      const len=v.getUint32(off+12,true);off+=16;
      const jb=f.payload.subarray(off,off+Math.min(len,8));
      icStats.lastThumbMagic=[...jb];
      if(jb.length<2||jb[0]!==0xFF||jb[1]!==0xD8)icStats.badMagic=(icStats.badMagic||0)+1;
      const slice=blob.slice(off,off+len,"image/jpeg");
      off+=len;
      onThumb(id,sig,slice,f.reqId);
    }
  } else if(f.type===EV_EVENT){
    const ev=JSON.parse(new TextDecoder().decode(f.payload));
    icStats.lastEventAt=Date.now();icStats.lastEventEv=ev.ev;
    if(ev.ev==="action-queued"){
      const act=pendingActions.get(ev.tag);
      // The op is in the server's queue — it will finish in its own time.
      if(act)act.queued=true;
    }
    if(ev.ev==="action-done"){
      const act=pendingActions.get(ev.tag);
      if(act!=null){
        // A stale signature means the manifest entry predated a disk
        // change. The server re-syncs the entry and broadcasts the
        // refreshed item BEFORE this ack, so retry once with the new sig.
        if(!ev.ok&&/stale signature/.test(ev.error||"")&&!act.retried){
          // Crop entries re-anchor by content key (ids may have been
          // renumbered); other kinds keep the positional id.
          let ii=-1;
          if(act.kind==="crop"&&act.key)
            for(let j=0;j<items.length;j++)
              if(items[j]&&!items[j].removed&&itemKey(j)===act.key){ii=j;break}
          if(ii<0&&act.ids&&act.ids[0]!=null)ii=act.ids[0];
          const it=ii>=0?items[ii]:null;
          if(it&&!it.removed&&dataWs&&dataWs.readyState===1){
            act.retried=true;act.queued=false;act.at=Date.now();
            // Crop/resave don't remove the source — only delete/move
            // tombstone optimistically.
            if(act.kind!=="crop")it.removed=true;
            thumbs.delete(it.id);
            const dir=manifest.dirs[it.dir_index]||"";
            const payload=act.payload?{...act.payload,sig:it.sig}:
              {kind:act.kind,id:it.id,sig:it.sig};
            dataWs.send(frame(CL_ACTION,0,str(JSON.stringify({
              tag:ev.tag,...payload,path:dir?dir+"/"+it.name:it.name}))));
            scheduleDraw();
            return;
          }
        }
        pendingActions.delete(ev.tag);
        // Tombstones and restores arrive as manifest patches (ordered
        // ahead of the ack) — the ack only runs the pending counter,
        // stats, and surfaces failures.
        if(ev.ok&&crop){
          if(act.kind==="crop"){
            // Conversion stats: original = bytes at dispatch; new = the
            // output item's post-patch size (found by predicted name).
            let nb=0;
            for(let j=0;j<items.length;j++){
              const it3=items[j];
              if(it3&&!it3.removed&&
                 (cropDirName(j)===`${manifest.dirs[it3.dir_index]}|${act.outName}`||
                  itemKey(j)===act.key)){nb=it3.bytes||0;break}
            }
            const st=crop.stats.conv,sv=(act.origBytes||0)-nb;
            st.files++;st.orig+=act.origBytes||0;st.neu+=nb;
            st.min=st.min==null?sv:Math.min(st.min,sv);
            st.max=st.max==null?sv:Math.max(st.max,sv);
          }else if(act.kind==="delete"){
            crop.stats.delFiles++;crop.stats.delBytes+=ev.bytes||0;
          }
        }
        if(!ev.ok)statusEl.textContent=`${act.kind} failed: ${ev.error||"?"}`;
        scheduleDraw();
      }
    }
    if(ev.ev==="thumb-ready"){
      // The produced preview knows the source's natural dims — if the
      // manifest entry has none (sniff failed / stale), fill them in.
      const it=items[ev.id];
      if(it&&ev.w>0&&ev.h>0&&!(it.w>0&&it.h>0)){
        it.w=ev.w;it.h=ev.h;layoutDirty=true;scheduleDraw();
      }
    }
    if(ev.ev==="thumb-error"){
      // Server-side produce failure for a wanted thumbnail: mark the
      // tile failed (red mark + timed re-want, same as a decode
      // failure) instead of letting it spin forever. A sig mismatch
      // means the file changed since — ignore the stale report.
      const it=items[ev.id];
      icStats.srvErr=(icStats.srvErr||0)+1;
      icStats.lastSrvErr=ev.err||ev.kind||"";
      if(it&&!it.removed&&!(ev.sig&&ev.sig!==it.sig)){
        pending.delete(ev.id);
        for(const [reqId,s] of wantSlots){
          s.left.delete(ev.id);
          if(!s.left.size)wantSlots.delete(reqId);
        }
        pumpWants();
        const r=decRetry.get(ev.id)||{n:0,next:0};
        r.n++;
        r.next=Date.now()+Math.min(60000,250*(1<<Math.min(r.n,8)));
        decRetry.set(ev.id,r);
        srvErrs.set(ev.id,ev.err||ev.kind||"preview failed");
        statusEl.textContent=`preview failed: ${srvErrs.get(ev.id)}`;
      }
      scheduleDraw();
    }
    if(ev.ev==="scan-start"){scanning=true;scanEnded=false;scheduleDraw();}
    if(ev.ev==="scan-end"){scanning=false;scanEnded=true;
      if(ev.count===0&&!scanErrs.length)statusEl.textContent=
        "no images found — check the path, extensions and filters (use -r for subdirs)";
      else if(scanErrs.length)statusEl.textContent=
        `scan done — ${ev.count} images, ${scanErrs.length} errors (last: ${scanErrs[scanErrs.length-1]})`;
      scheduleDraw();}
    if(ev.ev==="scan-error"){scanErrs.push(ev.msg||"?");
      statusEl.textContent=`scan error: ${ev.msg}`;scheduleDraw();}
    if(ev.ev==="manifest-patch"){applyPatch(ev.patch||{});}
    if(ev.ev==="fs-changed"){refreshManifest().catch(()=>{});}
    if(ev.ev==="progress") statusEl.textContent=
      `previews ${ev.done}/${ev.queued}`;
  }
}

// ---- justified layout (same math as the native album) ----
let rows=[];
// `w`/`W` restrict the viewer: the grid lays out inside
// canvas.width*viewW and renders centered with margins.
let viewW=1.0;
const viewWpx=()=>canvas.width*viewW;
const xOff=()=>(canvas.width-viewWpx())/2;
let layoutDirty=true, layoutW=0;
function layout(){
  // Rows only change when items/tombstones, zoom, viewW or the canvas
  // width change — not on every scroll. Skip the O(N) rebuild otherwise.
  if(!layoutDirty&&canvas.width===layoutW)return;
  layoutDirty=false;layoutW=canvas.width;
  rows=[]; const W=viewWpx();
  const target=tileH*zoom;
  let cur=[], curW=0;
  for(let i=0;i<items.length;i++){
    const it=items[i];
    if(!it||it.removed)continue;   // tombstones/holes keep id positions
    const w=aspect(i)*target;
    if(curW+w>W&&cur.length){rows.push({ids:cur,w:curW});cur=[];curW=0;}
    cur.push(i);curW+=w;
  }
  if(cur.length)rows.push({ids:cur,w:curW,last:true});
}
function rowY(ri){let y=0;for(let r=0;r<ri;r++)y+=rowH(rows[r]);return y}
function rowH(row){
  const target=tileH*zoom, W=viewWpx();
  if(row.last)return Math.min(target,W/row.ids.reduce((s,i)=>s+aspect(i),0));
  return target*(W/row.w)/1||0;
}
// Item dims are authoritative; when the manifest has none (0x0 — sniff
// failed or a stale entry), fall back to the decoded thumbnail's real
// aspect so tiles never render stretched into a wrong box.
const aspect=i=>{const it=items[i];
  if(!it||it.removed)return 1;
  if(it.h>0&&it.w>0)return it.w/it.h;
  const b=thumbs.get(i);
  return b&&b.height>0?b.width/b.height:1};

function tileRects(){
  layout();   // no-op when clean — scrollToIndex may run before a draw
  const out=[];
  let y=0;
  for(const row of rows){
    const h=rowH(row); let x=xOff();
    const scale=row.last?h/(tileH*zoom):viewWpx()/row.w;
    for(const i of row.ids){
      const w=aspect(i)*tileH*zoom*scale;
      out.push({i,x,y,w,h});x+=w;
    }
    y+=h;
  }
  return out;
}

// After a bulk remove, land on the first live tile at/after `i`
// (falls back to the last live tile — the "last non deleted image").
function firstLiveAtOrAfter(i){
  for(let j=i;j<items.length;j++)if(items[j]&&!items[j].removed)return j;
  for(let j=Math.min(i,items.length-1);j>=0;j--)if(items[j]&&!items[j].removed)return j;
  return -1;
}
function scrollToIndex(i){
  const r=tileRects().find(t=>t.i===i);
  if(r)scrollY=Math.max(0,r.y-8*devicePixelRatio);
}

// ---- drag-select state (mode comes from the manifest) ----
let mouseSelect="sequence", drag=null, suppressClick=false;
const tileAt=(x,y)=>{
  for(const t of tileRects())
    if(x>=t.x&&x<t.x+t.w&&y>=t.y&&y<t.y+t.h)return t.i;
  return -1};
const tileNearest=(x,y)=>{
  let b=-1,bd=Infinity;
  for(const t of tileRects()){
    const dx=t.x+t.w/2-x,dy=t.y+t.h/2-y,d=dx*dx+dy*dy;
    if(d<bd){bd=d;b=t.i}}
  return b};

// ---- `f` fullscreen preview (1920-class JPEG from /bulk) ----
let fsMode=false, screenBmp=null, screenIdx=-1;
const fsBar=document.getElementById("fsbar"),
      fsPathEl=document.getElementById("fspath"),
      fsCopyEl=document.getElementById("fscopy");
const fsItemPath=i=>{
  const it=items[i];
  return it&&manifest?`${manifest.dirs[it.dir_index]}/${it.name}`:"";
};
fsCopyEl.onclick=()=>{
  const p=fsItemPath(focus);if(!p)return;
  const done=()=>{fsCopyEl.textContent="copied";
    setTimeout(()=>fsCopyEl.textContent="copy",1200)};
  const legacy=()=>{   // clipboard API needs a secure context
    const ta=document.createElement("textarea");ta.value=p;
    document.body.appendChild(ta);ta.select();
    try{document.execCommand("copy");done()}catch(e){}
    ta.remove();};
  if(navigator.clipboard)navigator.clipboard.writeText(p).then(done,legacy);
  else legacy();
};
// Last mouse position in client coords (-1 = outside). Consulted once
// when `f` mode is entered — the fullscreen preview does not follow
// the pointer; Left/Right arrows navigate instead.
let mouseX=-1, mouseY=-1;
const formatSize=b=>{
  const u=["B","KB","MB","GB","TB"];let i=0,v=b;
  while(v>=1024&&i<u.length-1){v/=1024;i++}
  return i?`${v.toFixed(1)} ${u[i]}`:`${v} ${u[i]}`;
};
const selBytes=()=>{let s=0;for(const i of selected)s+=(items[i]&&items[i].bytes)||0;return s};
const screenFetching=new Set();
// Fullscreen produce failures reported by the server (empty/w=0 HEAD) or
// a dead bulk request — id -> {msg, next retry ms}. Same 60 s cap as the
// thumbnail backoff so a permanently bad file doesn't refetch per frame.
const screenFail=new Map();
async function fetchScreen(i){
  const it=items[i];
  if(!it||it.removed||screenFetching.has(i))return;
  const sf=screenFail.get(i);
  if(sf&&sf.next>Date.now())return;
  screenFetching.add(i);
  try{
    const b=new Uint8Array(14),v=new DataView(b.buffer);
    v.setUint32(0,it.id,true);v.setBigUint64(4,BigInt(it.sig),true);
    v.setUint8(12,2);v.setUint8(13,80);   // fmt=2: ≤1920 screen preview
    const {body,head}=await bulkRequest(BK_GET_FULL,b);
    // w=0 head + empty body = server-side produce failure; the reason
    // rides after the fixed HEAD fields as UTF-8.
    if(!body.length||(head&&head.w===0)){
      screenFail.set(i,{msg:(head&&head.reason)||"preview unavailable",
        next:Date.now()+60000});
      if(fsMode)scheduleDraw();
      return;
    }
    const bmp=await createImageBitmap(new Blob([body],{type:"image/jpeg"}));
    screenBmp=bmp;screenIdx=i;screenFail.delete(i);if(fsMode)scheduleDraw();
  }catch(e){
    screenFail.set(i,{msg:String(e&&e.message||e),next:Date.now()+60000});
    if(fsMode)scheduleDraw();
  }finally{screenFetching.delete(i)}
}

// draw() is O(items) — during delete storms hundreds of patches and
// thumb pushes arrive per second, so calls are coalesced to one redraw
// per frame instead of one per event.
let drawQueued=false;
function scheduleDraw(){
  if(drawQueued)return;
  drawQueued=true;
  requestAnimationFrame(()=>{drawQueued=false;draw()});
}

// Rotating arc for a tile whose preview is still being generated. Driven
// by ensureSpin()'s rAF loop while any want is in flight — without it the
// spinner would only move when something else triggers a redraw.
function drawSpinner(cx,cy,r){
  const ph=performance.now()/1000*Math.PI*2*0.7;   // ~0.7 s per turn
  ctx.lineCap="round";
  ctx.strokeStyle="rgba(255,255,255,.14)";ctx.lineWidth=3;
  ctx.beginPath();ctx.arc(cx,cy,r,0,Math.PI*2);ctx.stroke();
  ctx.strokeStyle="rgba(255,255,255,.85)";
  ctx.beginPath();ctx.arc(cx,cy,r,ph,ph+Math.PI*0.9);ctx.stroke();
  ctx.lineCap="butt";
}
// Frames while previews are outstanding. draw() re-arms this as long as
// pending/wants remain, so it stops by itself when all thumbs arrived.
let spinRAF=false;
function ensureSpin(){
  if(spinRAF)return;
  spinRAF=true;
  requestAnimationFrame(()=>{spinRAF=false;draw()});
}

function draw(){
  const W=canvas.width=innerWidth*devicePixelRatio|0,
        H=canvas.height=innerHeight*devicePixelRatio|0;
  // The canvas is sized here, so the layout (which uses canvas.width) must
  // be (re)computed inside draw() — boot calls draw() before canvas.width
  // is meaningful otherwise.
  layout();
  // Deletions and resyncs shrink the grid — clamp the scroll position so
  // the viewport can't strand past the new content end.
  scrollY=Math.min(scrollY,Math.max(0,rowY(rows.length)-H));
  canvas.style.width=innerWidth+"px";canvas.style.height=innerHeight+"px";
  if(view==="crop"){drawCrop();return}
  ctx.fillStyle="#111";ctx.fillRect(0,0,W,H);
  fsBar.style.display=fsMode?"flex":"none";

  if(fsMode){
    ctx.fillStyle="#000";ctx.fillRect(0,0,W,H);
    const fi=focus,it=items[fi];
    if(screenIdx===fi&&screenBmp){
      const s=Math.min(W/screenBmp.width,H/screenBmp.height),
            w=screenBmp.width*s,h=screenBmp.height*s;
      ctx.drawImage(screenBmp,(W-w)/2,(H-h)/2,w,h);
    }else{
      const sf=screenFail.get(fi);
      if(sf&&sf.next>Date.now()){
        ctx.fillStyle="#888";ctx.font=`${16*devicePixelRatio}px monospace`;
        ctx.fillText(`preview unavailable — ${sf.msg}`,W/2-180*devicePixelRatio,H/2);
      }else{
        if(it&&!it.removed)fetchScreen(fi);
        ctx.fillStyle="#888";ctx.font=`${16*devicePixelRatio}px monospace`;
        ctx.fillText("loading fullscreen preview…",W/2-160*devicePixelRatio,H/2);
      }
    }
    fsPathEl.textContent=fsItemPath(fi);
    fsPathEl.title=fsPathEl.textContent;
    let liveFs=0;for(const it2 of items)if(it2&&!it2.removed)liveFs++;
    topEl.textContent=`${liveFs} images · fullscreen`;
    return;
  }
  // Missing tiles: everything on screen first, then the prefetch ring (one
  // screen ahead, a quarter behind). Rebuilt every frame so a scroll always
  // outranks whatever is still queued from the previous viewport — an
  // append-only queue lets offscreen ids starve the tiles you are looking at.
  const want=[], ahead=[], nowMs=Date.now();
  for(const t of tileRects()){
    const y=t.y-scrollY;
    const rt=decRetry.get(t.i);
    const missing=!thumbs.has(t.i)&&!pending.has(t.i)&&(!rt||rt.next<=nowMs);
    if(y+t.h>=0&&y<=H){
      if(missing){pending.set(t.i,Date.now());want.push(t.i)}
    }else if(missing&&y+t.h>=-H/4&&y<=H*2){
      pending.set(t.i,Date.now());ahead.push(t.i);
    }
    if(y+t.h<0||y>H)continue;
    const bmp=thumbs.get(t.i);
    if(bmp)ctx.drawImage(bmp,t.x,y,t.w,t.h);
    else{
      ctx.fillStyle="#1c1c1c";ctx.fillRect(t.x,y,t.w,t.h);
      // No bitmap yet: a want is in flight → spinner (the server is
      // generating/serving it); a failed decode shows a static dim mark.
      if(pending.has(t.i))drawSpinner(t.x+t.w/2,y+t.h/2,Math.min(16,t.w/6,t.h/6));
      else if(decRetry.has(t.i)){
        ctx.strokeStyle="rgba(255,90,90,.6)";ctx.lineWidth=2;ctx.lineCap="round";
        const cx=t.x+t.w/2,cy=y+t.h/2,r=Math.min(10,t.w/6,t.h/6);
        ctx.beginPath();
        ctx.moveTo(cx-r,cy-r);ctx.lineTo(cx+r,cy+r);
        ctx.moveTo(cx+r,cy-r);ctx.lineTo(cx-r,cy+r);
        ctx.stroke();ctx.lineCap="butt";
      }
    }
    if(selected.has(t.i)){ctx.strokeStyle="#4ea1ff";ctx.lineWidth=4;
      ctx.strokeRect(t.x+2,y+2,t.w-4,t.h-4);}
    if(t.i===focus){ctx.strokeStyle="#fff";ctx.lineWidth=2;
      ctx.strokeRect(t.x+5,y+5,t.w-10,t.h-10);}
  }
  if(drag&&drag.rect){
    const r=drag.rect,y=r.y-scrollY;
    ctx.fillStyle="rgba(78,161,255,0.22)";ctx.fillRect(r.x,y,r.w,r.h);
    ctx.strokeStyle="#4ea1ff";ctx.lineWidth=2;ctx.strokeRect(r.x,y,r.w,r.h);
  }
  // Keep animating while the server still owes us previews.
  if(pending.size||wantQ.length||decJobs.size)ensureSpin();
  // Replace the queue with the current wish-list; release the `pending`
  // marker of anything dropped so a later frame can request it again.
  const wanted=new Set(want.concat(ahead));
  for(const id of wantQ)if(!wanted.has(id))pending.delete(id);
  wantQ=want.concat(ahead);
  pumpWants();
  let delQ=0,movQ=0,live=0;
  for(const a of pendingActions.values()){if(a.kind==="delete")delQ++;else if(a.kind==="move")movQ++}
  for(const it of items)if(it&&!it.removed)live++;
  topEl.textContent=`${live} images · ${thumbs.size} cached · ${selected.size} selected`+
    `${selected.size?` (${formatSize(selBytes())})`:""}${delQ?` · deleting ${delQ}`:""}`+
    `${movQ?` · moving ${movQ}`:""}${srvErrs.size?` · ${srvErrs.size} failed`:""}`+
    `${scanning?" · scanning…":""}`;
}

let dataWs=null;

// ---- input ----
// Tags carry a per-client random namespace in the high 12 bits — the
// action-done broadcast reaches every client, so foreign tags must not
// collide with ours. (Multiplication, not << — JS bitwise ops go int32
// and would turn high tags negative.)
let pendingTagBase=Math.floor(Math.random()*0x1000)*0x100000, pendingCtr=0,
    pendingActions=new Map();
const nextTag=()=>pendingTagBase+((pendingCtr++)&0xfffff);
addEventListener("wheel",e=>{if(fsMode||view==="crop")return;scrollY=Math.max(0,scrollY+e.deltaY*devicePixelRatio);scheduleDraw()});
addEventListener("keydown",e=>{
  if(view==="crop"){cropKey(e);return}
  const cols=()=>Math.max(1,Math.floor(canvas.width/(tileH*zoom)));
  if(e.key==="+"||e.key==="="){zoom*=1.1;layoutDirty=true;scheduleDraw()}
  else if(e.key==="-"){zoom/=1.1;layoutDirty=true;scheduleDraw()}
  else if(e.key.toLowerCase()==="w"&&!e.ctrlKey&&!e.metaKey){viewW=e.shiftKey?Math.min(1,viewW*1.25):Math.max(0.05,viewW/1.25);layoutDirty=true;scheduleDraw()}
  else if(e.key==="Delete"||(e.key.toLowerCase()==="m"&&!e.ctrlKey&&!e.metaKey)){
    const kind=e.key==="Delete"?"delete":"move";
    // No selection → the focused tile is the target (native parity).
    const targets=selected.size?[...selected]:
      (items[focus]&&!items[focus].removed?[focus]:[]);
    const at=targets.length?Math.min(...targets):focus;
    for(const i of targets){
      const it=items[i];if(!it||it.removed)continue;const tag=nextTag();
      pendingActions.set(tag,{kind,at:Date.now(),queued:false,ids:[it.id]});
      // Optimistic: the tile vanishes now, the FS op lands async.
      it.removed=true;thumbs.delete(it.id);
      // `path` is the resync-proof target: ids are positional and get
      // reassigned by manifest rebuilds, the path does not.
      const dir=manifest.dirs[it.dir_index]||"";
      dataWs.send(frame(CL_ACTION,0,str(JSON.stringify({
        tag,kind,id:it.id,sig:it.sig,
        path:dir?dir+"/"+it.name:it.name}))));
    }
    selected.clear();layoutDirty=true;
    // Scroll to the survivor at the deletion point (or the last
    // remaining image when the deleted block ran to the end) — but
    // only when it isn't already on screen: deleting visible tiles
    // reflows the next rows into view on their own.
    const f=firstLiveAtOrAfter(at);
    if(f>=0){
      focus=f;anchor=f;
      const r=tileRects().find(t=>t.i===f);
      if(!(r&&r.y+r.h>scrollY&&r.y<scrollY+canvas.height))scrollToIndex(f);
    }
    scheduleDraw();
  }
  else if((e.key==="f"||e.key==="F")&&!e.ctrlKey&&!e.metaKey&&!e.repeat){
    // Toggle fullscreen preview. Hover picks the entry image once;
    // from then on only Left/Right move the viewed image.
    if(fsMode)fsMode=false;
    else{
      fsMode=true;
      const h=tileAt(mouseX*devicePixelRatio,mouseY*devicePixelRatio+scrollY);
      if(h>=0){focus=h;anchor=h}
    }
    scheduleDraw();
  }
  else if(e.key==="Escape"&&fsMode){fsMode=false;scheduleDraw()}
  else if(e.key==="c"&&!e.ctrlKey&&!e.metaKey&&!e.altKey){
    // Crop the focused tile — single-image session, Esc/save returns here.
    if(items[focus]&&!items[focus].removed)enterCrop({idx:focus});
  }
  else if(e.key==="Escape"){}
  else if(e.key.startsWith("Arrow")){
    if(fsMode){
      // Fullscreen mode: Left/Right step through live images, skipping
      // tombstones; Up/Down do nothing.
      if(e.key==="ArrowLeft"||e.key==="ArrowRight"){
        const dir=e.key==="ArrowLeft"?-1:1;
        for(let j=focus+dir;j>=0&&j<items.length;j+=dir)
          if(items[j]&&!items[j].removed){focus=j;anchor=j;break}
        scheduleDraw();
      }
      e.preventDefault();return;
    }
    const n=items.length;let nf=focus;
    if(e.key==="ArrowRight")nf=Math.min(n-1,focus+1);
    if(e.key==="ArrowLeft")nf=Math.max(0,focus-1);
    if(e.key==="ArrowDown")nf=Math.min(n-1,focus+cols());
    if(e.key==="ArrowUp")nf=Math.max(0,focus-cols());
    if(e.ctrlKey){focus=nf}
    else if(e.shiftKey){const[a,b]=[Math.min(anchor,nf),Math.max(anchor,nf)];
      for(let i=a;i<=b;i++)if(items[i]&&!items[i].removed)selected.add(i);focus=nf}
    else{focus=nf;anchor=nf;selected=new Set([nf])}
    scheduleDraw();
  }
  else if(e.key==="Home"||e.key==="End"){
    // Jump to the first/last live image — the selection is never reset:
    // plain Home/End only moves focus (anchor stays put so a later
    // Shift+Arrow still extends from where the user anchored), and
    // Shift+Home/End extends the selection from the anchor to the edge.
    const t=items.length?
      (e.key==="Home"?firstLiveAtOrAfter(0):firstLiveAtOrAfter(items.length-1)):-1;
    if(t>=0){
      if(e.shiftKey){const[a,b]=[Math.min(anchor,t),Math.max(anchor,t)];
        for(let i=a;i<=b;i++)if(items[i]&&!items[i].removed)selected.add(i);}
      focus=t;
      const r=tileRects().find(t2=>t2.i===t),H=canvas.height,m=8*devicePixelRatio;
      if(r){
        if(r.y<scrollY)scrollY=Math.max(0,r.y-m);          // above → top-align
        else if(r.y+r.h>scrollY+H)scrollY=r.y+r.h+m-H;   // below → bottom-align
      }
    }
    scheduleDraw();e.preventDefault();
  }
  else if(e.key==="d"||e.key==="D"){
    // Download the untouched original file of the focused tile.
    const it=items[focus];
    if(it&&!it.removed){
      const a=document.createElement("a");
      a.href=`/orig?id=${it.id}&token=${encodeURIComponent(token)}`;
      a.download=it.name;document.body.appendChild(a);a.click();a.remove();
    }
    e.preventDefault();
  }
  else if(e.key===" "){selected.has(focus)?selected.delete(focus):selected.add(focus);scheduleDraw();e.preventDefault()}
  else if(e.key==="a"&&e.ctrlKey){for(let i=0;i<items.length;i++)if(items[i]&&!items[i].removed)selected.add(i);scheduleDraw();e.preventDefault()}
});
canvas.addEventListener("mousedown",e=>{
  if(view==="crop"){
    if(e.button!==0)return;
    cropPointerDown(e.clientX*devicePixelRatio,e.clientY*devicePixelRatio,
      e.ctrlKey||e.metaKey);
    e.preventDefault();return;
  }
  if(fsMode||e.button!==0)return;
  const x=e.clientX*devicePixelRatio,y=e.clientY*devicePixelRatio+scrollY;
  const a=tileAt(x,y);
  drag={x0:x,y0:y,anchor:a>=0?a:tileNearest(x,y),
    mode:(e.ctrlKey||e.metaKey)?2:(e.shiftKey?1:0),
    base:new Set(selected),rect:null};
  e.preventDefault();
});
addEventListener("mousemove",e=>{
  mouseX=e.clientX;mouseY=e.clientY;
  if(view==="crop"){cropPointerMove(e.clientX*devicePixelRatio,e.clientY*devicePixelRatio);return}
  if(fsMode)return;   // fullscreen view does not follow the pointer
  if(!drag)return;
  const x=e.clientX*devicePixelRatio,y=e.clientY*devicePixelRatio+scrollY;
  const dx=x-drag.x0,dy=y-drag.y0;
  if(!drag.rect&&dx*dx+dy*dy<36)return;   // <6px = still a click
  drag.rect={x:Math.min(drag.x0,x),y:Math.min(drag.y0,y),
    w:Math.abs(dx),h:Math.abs(dy)};
  let hits;
  if(mouseSelect==="rubber-band"){
    hits=new Set();
    for(const t of tileRects())
      if(t.x<drag.rect.x+drag.rect.w&&t.x+t.w>drag.rect.x&&
         t.y<drag.rect.y+drag.rect.h&&t.y+t.h>drag.rect.y)hits.add(t.i);
  }else{
    // sequence: contiguous index run anchor..cursor-tile
    hits=new Set();
    const c0=tileAt(x,y),cur=c0>=0?c0:tileNearest(x,y);
    if(drag.anchor<0)drag.anchor=cur;
    if(drag.anchor>=0&&cur>=0)
      for(let i=Math.min(drag.anchor,cur);i<=Math.max(drag.anchor,cur);i++)
        if(items[i]&&!items[i].removed)hits.add(i);
  }
  const b=drag.base;
  selected=drag.mode===1?new Set([...b,...hits])
    :drag.mode===2
      ?new Set([...b].filter(i=>!hits.has(i))
        .concat([...hits].filter(i=>!b.has(i))))
      :hits;
  scheduleDraw();
});
addEventListener("mouseup",e=>{
  if(e.button!==0)return;
  if(view==="crop"){if(crop)crop.drag=null;scheduleDraw();return}
  if(drag&&drag.rect)suppressClick=true;
  drag=null;scheduleDraw();
});
addEventListener("keyup",e=>{
  if(view!=="crop"||!crop)return;
  if(crop.arrows.has(e.key)){crop.arrows.delete(e.key);scheduleDraw()}
  if(e.key.toLowerCase()==="p"&&crop.previewOn){
    crop.previewOn=false;crop.previewBmp=null;scheduleDraw();
  }
});
addEventListener("blur",()=>{
  if(crop){crop.arrows.clear();crop.drag=null;
    if(crop.previewOn){crop.previewOn=false;crop.previewBmp=null;scheduleDraw()}
  }
});
document.addEventListener("mouseleave",()=>{mouseX=mouseY=-1});
canvas.addEventListener("click",e=>{
  if(view==="crop"){cropClickDevice(e.clientX*devicePixelRatio,e.clientY*devicePixelRatio);return}
  if(fsMode)return;
  if(suppressClick){suppressClick=false;return}
  const mx=e.clientX*devicePixelRatio,my=e.clientY*devicePixelRatio+scrollY;
  for(const t of tileRects()){
    if(mx>=t.x&&mx<t.x+t.w&&my>=t.y&&my<t.y+t.h){
      if(e.shiftKey){const[a,b]=[Math.min(anchor,t.i),Math.max(anchor,t.i)];
        for(let i=a;i<=b;i++)if(items[i]&&!items[i].removed)selected.add(i)}
      else if(e.ctrlKey||e.metaKey){selected.has(t.i)?selected.delete(t.i):selected.add(t.i);anchor=t.i}
      else{selected=new Set([t.i]);anchor=t.i}
      focus=t.i;scheduleDraw();break;
    }
  }
});
// Double-click a tile: crop it as a single-image session (Esc returns
// here). The first click already focused/selected it.
canvas.addEventListener("dblclick",e=>{
  if(view==="crop"||fsMode)return;
  const mx=e.clientX*devicePixelRatio,my=e.clientY*devicePixelRatio+scrollY;
  for(const t of tileRects()){
    if(mx>=t.x&&mx<t.x+t.w&&my>=t.y&&my<t.y+t.h){
      if(items[t.i]&&!items[t.i].removed)enterCrop({idx:t.i});
      return;
    }
  }
});
addEventListener("resize",()=>{layoutDirty=true;scheduleDraw()});

// ---- debug instrumentation (ic() / icServer() in the JS console) ----
const icStats={wantSent:0,thumbRecv:0,thumbDrop:0,thumbDup:0,batchRecv:0,
  thumbOk:0,decFail:0,resyncs:0,restored:0,thumbClears:0,
  lastFrameAt:0,lastFrameType:0,lastEventAt:0,lastEventEv:"",
  lastThumbMagic:null,frames:{},errs:[]};
const decJobs=new Map();   // thumb id -> {w:workerIdx,at:ms} in decode
window.addEventListener("error",e=>{
  icStats.errs.push(`${Date.now()}: ${e.message} @${e.lineno}`);
  if(icStats.errs.length>50)icStats.errs.shift()});
window.addEventListener("unhandledrejection",e=>{
  icStats.errs.push(`${Date.now()}: rejection ${e.reason}`);
  if(icStats.errs.length>50)icStats.errs.shift()});
// Snapshot of everything that can stall the thumbnail pipeline.
window.ic=function(){
  const now=Date.now(),s={
    items:items.length,
    live:items.reduce((n,i)=>n+(i&&!i.removed?1:0),0),
    manifestVersion:manifest&&manifest.version,
    dirs:manifest?manifest.dirs.length:0,
    thumbs:thumbs.size,
    pending:pending.size,
    pendingOldestMs:pending.size?Math.max(...[...pending.values()].map(at=>now-at)):0,
    pendingIds:[...pending.keys()],
    wantQ:wantQ.length,
    wantSlots:[...wantSlots].map(([id,sl])=>({req:id,left:sl.left.size,
      ids:[...sl.left],ageMs:now-sl.at})),
    scanning,scanErrs,reloading,
    ws:{data:dataWs&&dataWs.readyState,bulk:bulkWs&&bulkWs.readyState},
    stats:icStats,
    decJobs:[...decJobs].map(([id,j])=>({id,w:j.w,ageMs:now-j.at})),
    decRetry:[...decRetry].map(([id,r])=>({id,n:r.n,nextInMs:r.next-now})),
    decWorkers:decPool.length,
    fsMode,focus,screenIdx,screenFetching:[...screenFetching],
    pendingActions:[...pendingActions].map(([t,a])=>({tag:t,kind:a.kind,
      queued:a.queued,ids:a.ids,ageMs:now-a.at})),
    layout:{rows:rows.length,scrollY,tileH,zoom},
    // Manifest entry sanity: 0x0 dims here = aspect falls back to 1 and
    // tiles render square/stretched; a sig that doesn't match the file on
    // disk = every action fails "stale signature".
    sample:(function(){const out=[];
      for(let i=0;i<items.length&&out.length<6;i++){
        const it=items[i];if(!it)continue;
        const b=thumbs.get(i);
        out.push({id:i,name:it.name,w:it.w,h:it.h,sig:String(it.sig),
          dir:manifest?manifest.dirs[it.dir_index]:undefined,
          thumb:b?`${b.width}x${b.height}`:null});}
      return out})(),
  };
  console.log(s);
  return s;
};
// Server-side counters (/debugz) — resolves "is the server still pushing?".
window.icServer=function(){
  return fetch("/debugz").then(r=>r.json()).then(j=>{console.log(j);return j});
};

// ============================ crop mode ============================
// Web port of the native crop UI (src/app/mod.rs, src/app/canvas.rs,
// src/selection.rs, src/ui.rs): same keys, same selection/handle math,
// same status strings and end screens — over the /bulk channel instead
// of wgpu. Entered when the manifest's mode is "Crop" (crop --serve),
// or from the album via 'c'/double-click (single-image session that
// drops back to the grid when done).
let view="album", crop=null;
let scanEnded=false;
// Set when a manifest resync/refresh renumbered every id — the crop
// cursor's positional slot fallback must not trust it until re-anchored.
let manifestResynced=false;
const CROP_HELP="Enter: Save | Space: Next | S: Skip | Backspace: Prev | Delete: Trash | R: Rotate | P: Preview | A: Select All | H/W: Full Height/Width | Esc: Clear/Quit";
const ROT_OPS=["None","Cw90","Rot180","Ccw90"];   // indexed by quarter turns
const hudEl=document.getElementById("hud");
const cropFmtName=()=>manifest&&manifest.format||"Avif";
const cropFmtExt=()=>({Jpg:"jpg",Png:"png",Webp:"webp",Avif:"avif"})[cropFmtName()]||cropFmtName().toLowerCase();
const cropQuality=()=>(manifest&&manifest.quality)|0||70;
const cropResaveOn=()=>!!(manifest&&manifest.resave);
const cropSkipUnloadable=()=>!manifest||manifest.skip_unloadable!==false;

const liveItems=()=>{let n=0;for(const it of items)if(it&&!it.removed)n++;return n};
const cropDirName=i=>{const it=items[i];return it?`${manifest.dirs[it.dir_index]}|${it.name}`:null};
const cropPathOf=i=>{const it=items[i];if(!it)return"";const d=manifest.dirs[it.dir_index]||"";return d?d+"/"+it.name:it.name};
// Rust Path::extension / with_extension semantics.
const cropExtOf=name=>{const i=name.lastIndexOf(".");return i>0?name.slice(i+1).toLowerCase():(i===0?null:"")};
function withExtName(name,ext){
  const i=name.lastIndexOf(".");
  if(i<=0)return name+"."+ext;                    // ".hidden"/no ext → append
  if(i===name.length-1)return name.slice(0,-1)+"."+ext;  // "a." → "a.ext"
  return name.slice(0,i)+"."+ext;
}
// Scope bounds: single-image sessions (album 'c') confine navigation to
// exactly one manifest slot; "all" sessions roam the whole live list.
const cropLo=()=>crop.all?0:crop.singleIdx;
const cropHi=()=>crop.all?items.length:crop.singleIdx+1;
function cropFirstLive(){const lo=cropLo(),hi=cropHi();
  for(let i=lo;i<hi;i++)if(items[i]&&!items[i].removed)return i;return -1}
function cropNextLive(i){const hi=cropHi();
  for(let j=i+1;j<hi;j++)if(items[j]&&!items[j].removed)return j;return -1}
function cropPrevStrict(i){const lo=cropLo();
  for(let j=Math.min(i,cropHi())-1;j>=lo;j--)if(items[j]&&!items[j].removed)return j;return -1}
function cropLastLive(){const hi=cropHi(),lo=cropLo();
  for(let j=hi-1;j>=lo;j--)if(items[j]&&!items[j].removed)return j;return -1}
function cropOrdinal(idx){
  let n=0,tot=0,lo=cropLo(),hi=cropHi();
  for(let i=lo;i<hi;i++){const it=items[i];if(!it||it.removed)continue;tot++;if(i<=idx)n++}
  return{n:Math.max(n,1),tot:Math.max(tot,1)};
}

// ---- identity / sync ----
// The current image is tracked by content key (dir|name|sig), falling
// back to dir|name (sig churn), then to its manifest slot — needed
// because an in-place crop/resave rewrites name+sig under the same id.
function cropResolveIdx(){
  const c=crop;if(!c)return -1;
  if(c.key)for(let i=0;i<items.length;i++)
    if(items[i]&&!items[i].removed&&itemKey(i)===c.key)return i;
  if(c.dirName)for(let i=0;i<items.length;i++)
    if(items[i]&&!items[i].removed&&cropDirName(i)===c.dirName)return i;
  if(!manifestResynced&&c.idx>=0&&c.idx<items.length){
    const it=items[c.idx];if(it&&!it.removed)return c.idx}
  return -1;
}
// Called after every manifest mutation: re-anchor the cursor, reload
// when the underlying file changed, or move on when it departed.
function cropSync(){
  const c=crop;if(!c||view!=="crop")return;
  const r=cropResolveIdx();
  // Positional fallback stays disabled until a content-key resolve
  // succeeds — after a resync, c.idx may point at a different file.
  if(r>=0)manifestResynced=false;
  if(r>=0){
    const it=items[r];
    const changed=itemKey(r)!==c.key||cropDirName(r)!==c.dirName;
    c.idx=r;
    if(changed||(c.state==="empty"&&it&&!it.removed))cropLoad(r,{});
    scheduleDraw();return;
  }
  cropItemGone();
}
function cropItemGone(){
  const c=crop;if(!c||view!=="crop")return;
  if(!crop.all){exitCrop();return}
  const pos=c.idx;
  let nxt=pos>=0?cropNextLive(pos):cropFirstLive();
  if(nxt<0)nxt=cropPrevStrict(pos>=0?pos:items.length);
  if(nxt>=0){cropLoad(nxt,{});return}
  statusEl.textContent=scanEnded?"No images remaining":"Waiting for directory scan…";
  scheduleDraw();
}

// ---- image fetch (GET_FULL fmt=1: ≤3840 JPEG + decoded dims) ----
const CROP_CACHE_MAX=6;
const cropCache=new Map();   // itemKey -> {bmp0,nw,nh} (unrotated bitmap)
function cropCacheGet(k){const v=cropCache.get(k);
  if(v){cropCache.delete(k);cropCache.set(k,v)}return v}
function cropCachePut(k,v){cropCache.delete(k);cropCache.set(k,v);
  while(cropCache.size>CROP_CACHE_MAX)cropCache.delete(cropCache.keys().next().value)}
async function cropFetchFull(it,fmt,q){
  const b=new Uint8Array(14),v=new DataView(b.buffer);
  v.setUint32(0,it.id,true);v.setBigUint64(4,BigInt(it.sig||"0"),true);
  v.setUint8(12,fmt);v.setUint8(13,q);
  return bulkRequest(BK_GET_FULL,b);
}
function cropFinishLoad(bmp0,nw,nh,seq,ck){
  const c=crop;if(!c||view!=="crop"||seq!==c.fetchSeq)return;
  let bmp=bmp0;
  for(let q=0;q<c.quarters;q++)bmp=rotateBitmap90(bmp,true);
  c.bmp=bmp;c.state="ready";
  const it=items[c.idx];
  // Natural decoded dims (pre-user-rotation) — head first (it reports
  // the decoded image), then manifest sniff, then the bitmap itself.
  c.natW=nw>0?nw:(it&&it.w>0?it.w:bmp0.width);
  c.natH=nh>0?nh:(it&&it.h>0?it.h:bmp0.height);
  cropCachePut(ck,{bmp0,nw:c.natW,nh:c.natH});
  const o=cropOrdinal(c.idx);
  statusEl.textContent=`Loaded ${cropPathOf(c.idx)} (${o.n}/${o.tot})`;
  scheduleDraw();
}
function cropFailLoad(seq,it,e){
  const c=crop;if(!c||view!=="crop"||seq!==c.fetchSeq)return;
  c.state="failed";c.failMsg=String(e&&e.message||e);
  const o=cropOrdinal(c.idx);
  statusEl.textContent=`Failed to load ${cropPathOf(c.idx)} (${o.n}/${o.tot})`;
  scheduleDraw();
  // Auto-skip unloadable images (desktop advance_inner(skip_resave=true)).
  if(cropSkipUnloadable())cropAdvanceInner(true);
}
function cropLoad(idx,opts={}){
  const c=crop;if(!c||view!=="crop")return;
  const it=items[idx];
  const seq=++c.fetchSeq;
  c.idx=idx;
  c.drag=null;c.previewOn=false;c.previewBmp=null;c.escLeft=0;
  c.sels=[];c.arrows=new Set();
  c.quarters=(opts.quarters|0)&3;
  c.key=it?itemKey(idx):null;
  c.dirName=it?cropDirName(idx):null;
  c.natW=it?it.w:0;c.natH=it?it.h:0;
  c.bmp=null;c.state=it&&!it.removed?"loading":"empty";
  if(it){const o=cropOrdinal(idx);
    statusEl.textContent=`Loading ${cropPathOf(idx)} (${o.n}/${o.tot})`}
  scheduleDraw();
  if(!it||it.removed)return;
  const ck=opts.cacheKey||c.key,hit=cropCacheGet(ck);
  if(hit){cropFinishLoad(hit.bmp0,hit.nw,hit.nh,seq,ck);return}
  cropFetchFull(it,1,90).then(async r=>{
    if(seq!==c.fetchSeq||view!=="crop")return;
    let body=r.body,head=r.head,nw=(head&&head.w)||0,nh=(head&&head.h)||0;
    if(!body.length||(head&&head.w===0)){
      // Server-side produce failed — retry with the untouched original;
      // the browser decodes it (EXIF orientation applied natively).
      try{
        const r2=await cropFetchFull(it,0,0);
        if(seq!==c.fetchSeq||view!=="crop")return;
        body=r2.body;head=r2.head;nw=(head&&head.w)||nw;nh=(head&&head.h)||nh;
        // FMT_ORIGINAL reports header-sniffed dims — 0 just means the
        // sniffer doesn't know the format; the bytes may still decode.
        if(!body.length)throw new Error((head&&head.reason)||"unavailable");
        const bmp=await createImageBitmap(new Blob([body],{type:"application/octet-stream"}));
        if(seq!==c.fetchSeq||view!=="crop")return;
        cropFinishLoad(bmp,nw||bmp.width,nh||bmp.height,seq,ck);
      }catch(e2){cropFailLoad(seq,it,e2)}
      return;
    }
    try{
      const bmp=await createImageBitmap(new Blob([body],{type:"image/jpeg"}));
      if(seq!==c.fetchSeq||view!=="crop")return;
      cropFinishLoad(bmp,nw||bmp.width,nh||bmp.height,seq,ck);
    }catch(e){cropFailLoad(seq,it,e)}
  }).catch(e=>{if(seq===c.fetchSeq)cropFailLoad(seq,it,e)});
}
function rotateBitmap90(src,cw){
  const w=src.width,h=src.height;
  const cv=document.createElement("canvas");cv.width=h;cv.height=w;
  const g=cv.getContext("2d");
  g.imageSmoothingEnabled=false;
  g.translate(cw?h:0,cw?0:w);
  g.rotate(cw?Math.PI/2:-Math.PI/2);
  g.drawImage(src,0,0);
  return cv;
}

// ---- selections (src/selection.rs port; rects in displayed-bmp px) ----
const clamp=(v,a,b)=>Math.min(Math.max(v,a),b);
function selFromPoints(ax,ay,bx,by,bw,bh){
  let x0=clamp(Math.min(ax,bx),0,bw),x1=clamp(Math.max(ax,bx),0,bw);
  let y0=clamp(Math.min(ay,by),0,bh),y1=clamp(Math.max(ay,by),0,bh);
  if(x1<=x0){x1=Math.min(x0+1,bw);x0=Math.max(x1-1,0)}
  if(y1<=y0){y1=Math.min(y0+1,bh);y0=Math.max(y1-1,0)}
  return{x0,y0,x1,y1};
}
function selClampInto(s,bw,bh){
  s.x0=clamp(s.x0,0,bw);s.x1=clamp(s.x1,0,bw);
  s.y0=clamp(s.y0,0,bh);s.y1=clamp(s.y1,0,bh);
  if(s.x1<=s.x0){s.x1=Math.min(s.x0+1,bw);s.x0=Math.max(s.x1-1,0)}
  if(s.y1<=s.y0){s.y1=Math.min(s.y0+1,bh);s.y0=Math.max(s.y1-1,0)}
}
// SelectionHandle::ALL order: edges then corners (top,bottom,left,right,tl,tr,bl,br)
const H_TOP=0,H_BOT=1,H_LEFT=2,H_RIGHT=3,H_TL=4,H_TR=5,H_BL=6,H_BR=7;
function selAdjusted(r,h,dx,dy,bw,bh){
  const s={x0:r.x0,y0:r.y0,x1:r.x1,y1:r.y1};
  switch(h){
    case H_TOP:s.y0=clamp(s.y0+dy,0,s.y1-1);break;
    case H_BOT:s.y1=clamp(s.y1+dy,s.y0+1,bh);break;
    case H_LEFT:s.x0=clamp(s.x0+dx,0,s.x1-1);break;
    case H_RIGHT:s.x1=clamp(s.x1+dx,s.x0+1,bw);break;
    case H_TL:s.x0=clamp(s.x0+dx,0,s.x1-1);s.y0=clamp(s.y0+dy,0,s.y1-1);break;
    case H_TR:s.x1=clamp(s.x1+dx,s.x0+1,bw);s.y0=clamp(s.y0+dy,0,s.y1-1);break;
    case H_BL:s.x0=clamp(s.x0+dx,0,s.x1-1);s.y1=clamp(s.y1+dy,s.y0+1,bh);break;
    case H_BR:s.x1=clamp(s.x1+dx,s.x0+1,bw);s.y1=clamp(s.y1+dy,s.y0+1,bh);break;
  }
  selClampInto(s,bw,bh);return s;
}
// to_u32_bounds on the displayed bitmap (preview path).
function selU32Bmp(r){
  const w=r.x1-r.x0,h=r.y1-r.y0;
  if(w<1||h<1)return null;
  return[Math.max(0,Math.round(r.x0)),Math.max(0,Math.round(r.y0)),Math.round(w),Math.round(h)];
}
// sels (displayed bmp px, user-rotated) → wire [x,y,w,h] in decoded
// natural coords, pre-rotation. Inverse of the server's forward transform
// (actions.rs rotates each rect into post-rotation space itself).
// Mirrors to_u32_bounds: reject <1 displayed px, round in displayed
// space, THEN unrotate and scale to decoded dims.
function selToWire(r,c){
  const b=selU32Bmp(r);if(!b)return null;
  const [bx,by,bw,bh]=b;
  const dw=c.bmp.width,dh=c.bmp.height,q=c.quarters;
  const unrot=(x,y)=>{
    switch(q){
      case 1:return[y,dw-x];
      case 2:return[dw-x,dh-y];
      case 3:return[dh-y,x];
      default:return[x,y];
    }};
  const p0=unrot(bx,by),p1=unrot(bx+bw,by+bh);
  const uw=q%2?dh:dw,uh=q%2?dw:dh;
  const x0=clamp(Math.min(p0[0],p1[0]),0,uw),x1=clamp(Math.max(p0[0],p1[0]),0,uw);
  const y0=clamp(Math.min(p0[1],p1[1]),0,uh),y1=clamp(Math.max(p0[1],p1[1]),0,uh);
  const sx=c.natW/uw,sy=c.natH/uh;
  let X=x0*sx,Y=y0*sy,W=(x1-x0)*sx,H=(y1-y0)*sy;
  if(W<1||H<1)return null;
  X=Math.max(0,X);Y=Math.max(0,Y);
  return[Math.round(X),Math.round(Y),Math.round(W),Math.round(H)];
}

// ---- geometry (src/ui.rs ImageMetrics port, device px) ----
function cropMetrics(bw,bh){
  const W=canvas.width,H=canvas.height;
  const s=Math.max(Math.min(W/Math.max(bw,1),H/Math.max(bh,1)),0.01);
  const dw=bw*s,dh=bh*s;
  return{s,ox:(W-dw)/2,oy:(H-dh)/2,dw,dh};
}
const selScreenRect=(r,m)=>({x0:m.ox+r.x0*m.s,y0:m.oy+r.y0*m.s,
                              x1:m.ox+r.x1*m.s,y1:m.oy+r.y1*m.s});
// SelectionHandle::handle_rect in screen space.
function handleRectOf(sr,h){
  const T=10*devicePixelRatio,L20=20*devicePixelRatio,L100=100*devicePixelRatio;
  const w=sr.x1-sr.x0,hh=sr.y1-sr.y0,cx=(sr.x0+sr.x1)/2,cy=(sr.y0+sr.y1)/2;
  const ew=clamp(w,L20,L100),eh=clamp(hh,L20,L100);
  switch(h){
    case H_TOP:return{x:cx-ew/2,y:sr.y0-T/2,w:ew,h:T};
    case H_BOT:return{x:cx-ew/2,y:sr.y1-T/2,w:ew,h:T};
    case H_LEFT:return{x:sr.x0-T/2,y:cy-eh/2,w:T,h:eh};
    case H_RIGHT:return{x:sr.x1-T/2,y:cy-eh/2,w:T,h:eh};
    case H_TL:return{x:sr.x0-T/2,y:sr.y0-T/2,w:T,h:T};
    case H_TR:return{x:sr.x1-T/2,y:sr.y0-T/2,w:T,h:T};
    case H_BL:return{x:sr.x0-T/2,y:sr.y1-T/2,w:T,h:T};
    case H_BR:return{x:sr.x1-T/2,y:sr.y1-T/2,w:T,h:T};
  }
}
// selection_color: HSV hue = index*0.618034, s=.8 v=1
function selColor(i){
  const h=(i*0.618034)%1,f=h*6,ff=f-Math.floor(f);
  const p=1-0.8,q=1-ff*0.8,t=1-(1-ff)*0.8;
  let r,g,b;switch(Math.floor(f)%6){
    case 0:r=1,g=t,b=p;break;case 1:r=q,g=1,b=p;break;
    case 2:r=p,g=1,b=t;break;case 3:r=p,g=q,b=1;break;
    case 4:r=t,g=p,b=1;break;default:r=1,g=p,b=q}
  return`rgb(${Math.floor(r*255)},${Math.floor(g*255)},${Math.floor(b*255)})`;
}
// egui::ecolor::Hsva→rgb uses the standard HSV model — the math above.

// ---- text (draw_text_with_bg port) ----
function cropRR(x,y,w,h,r){
  ctx.beginPath();ctx.moveTo(x+r,y);
  ctx.arcTo(x+w,y,x+w,y+h,r);ctx.arcTo(x+w,y+h,x,y+h,r);
  ctx.arcTo(x,y+h,x,y,r);ctx.arcTo(x,y,x+w,y,r);ctx.closePath();
}
function cropText(x,y,ha,va,text,px,fam,color){
  const f=`${px*devicePixelRatio}px ${fam}`;
  ctx.font=f;
  const m=ctx.measureText(text);
  const tw=m.width,asc=m.actualBoundingBoxAscent||px*devicePixelRatio,
        desc=m.actualBoundingBoxDescent||px*devicePixelRatio*0.25,
        th=asc+desc;
  let rx=x,ry=y;
  if(ha==="center")rx=x-tw/2;else if(ha==="right")rx=x-tw;
  if(va==="middle")ry=y-th/2;else if(va==="bottom")ry=y-th;
  const e=4*devicePixelRatio;
  ctx.fillStyle="rgba(0,0,0,0.7)";
  cropRR(rx-e,ry-e,tw+2*e,th+2*e,4*devicePixelRatio);ctx.fill();
  ctx.fillStyle=color;ctx.textBaseline="top";ctx.fillText(text,rx,ry);
}

// ---- summary strings (fs_utils port) ----
function fmtSize(b){
  if(b===0)return"0 B";
  const KB=1024,MB=KB*1024,GB=MB*1024;
  if(b<KB)return`${b} B`;
  if(b<MB)return`${(b/KB).toFixed(1)} KB`;
  if(b<GB)return`${(b/MB).toFixed(1)} MB`;
  return`${(b/GB).toFixed(2)} GB`;
}
const fmtSigned=b=>b<0?"-"+fmtSize(-b):fmtSize(b);
function cropConvSummary(){
  const s=crop.stats.conv,files=s.files;
  // App::conversion_summary: no conversions yet → the short form.
  if(files===0)return"Total conversion savings: 0 B";
  const avg=((s.orig-s.neu)/files)|0;
  const per=` in ${files} file(s) (re)saved; per file min/avg/max: ${fmtSigned(s.min??0)} / ${fmtSigned(avg)} / ${fmtSigned(s.max??0)}`;
  if(s.orig>=s.neu)return`Total conversion savings: ${fmtSize(s.orig-s.neu)} (${fmtSize(s.orig)} -> ${fmtSize(s.neu)})${per}`;
  return`Total conversion size increase: ${fmtSize(s.neu-s.orig)} (${fmtSize(s.orig)} -> ${fmtSize(s.neu)})${per}`;
}
function cropDelSummary(){
  return`Total deleted: ${crop.stats.delFiles} file(s) (${fmtSize(crop.stats.delBytes)})`;
}
function cropPendingCount(){let n=0;for(const a of pendingActions.values())
  if(a.kind==="crop"||a.kind==="delete")n++;return n}

// ---- preview (generate_preview + combine_crops port) ----
function cropRegion(src,r){
  const cv=document.createElement("canvas");cv.width=Math.max(1,Math.round(r[2]));cv.height=Math.max(1,Math.round(r[3]));
  const g=cv.getContext("2d");
  g.drawImage(src,r[0],r[1],r[2],r[3],0,0,r[2],r[3]);
  return cv;
}
function combineCropsJS(crops){
  const cs=[...crops].sort((a,b)=>b[3]-a[3]);
  const total=cs.reduce((s,c)=>s+c[2]*c[3],0);
  const maxW=Math.ceil(Math.sqrt(total))*2;
  const placed=[];let cx=0,cy=0,rowH=0,W=0,H=0;
  for(const c of cs){
    if(cx+c[2]>maxW&&cx>0){cx=0;cy+=rowH;rowH=0}
    placed.push({x:cx,y:cy,c});
    rowH=Math.max(rowH,c[3]);cx+=c[2];
    W=Math.max(W,cx);H=Math.max(H,cy+rowH);
  }
  const cv=document.createElement("canvas");cv.width=W;cv.height=H;
  const g=cv.getContext("2d");
  for(const p of placed)g.drawImage(crop._srcImg,p.c[0],p.c[1],p.c[2],p.c[3],p.x,p.y,p.c[2],p.c[3]);
  return cv;
}
function cropMakePreview(){
  const c=crop;if(!c||!c.bmp)return null;
  const bounds=c.sels.map(selU32Bmp).filter(Boolean);
  if(!bounds.length)return null;
  c._srcImg=c.bmp;
  if(bounds.length===1)return cropRegion(c.bmp,bounds[0]);
  return combineCropsJS(bounds);
}

// ---- actions ----
function cropSavePending(i){
  const k=itemKey(i);
  for(const a of pendingActions.values())
    if(a.kind==="crop"&&a.key===k)return true;
  return false;
}
// Dispatch Action::Crop (sel=[] + rotate doubles as the resave path —
// the saver rotates the full decode then writes the whole frame).
function cropDispatch(i,fields,outName){
  const it=items[i];if(!it||it.removed||!dataWs||dataWs.readyState!==1)return null;
  const tag=nextTag(),key=itemKey(i);
  const action={kind:"crop",id:it.id,sig:it.sig,...fields};
  pendingActions.set(tag,{kind:"crop",at:Date.now(),queued:false,ids:[it.id],
    key,payload:action,outName,origBytes:it.bytes||0,itemId:it.id});
  const dir=manifest.dirs[it.dir_index]||"";
  dataWs.send(frame(CL_ACTION,0,str(JSON.stringify({...action,tag,
    path:cropPathOf(i)}))));
  return tag;
}
function cropAdvance(){cropAdvanceInner(false)}
function cropAdvanceInner(skipResave){
  const c=crop;if(!c||view!=="crop")return;
  const i=cropResolveIdx();
  const it=i>=0?items[i]:null;
  let outDN=null;
  // --resave: convert on the way out when the file isn't in the target
  // format already (desktop advance_inner; skip_resave on S/auto-skip).
  if(cropResaveOn()&&!skipResave&&it&&!it.removed){
    const ext=cropExtOf(it.name);
    if(ext!==null&&ext!==cropFmtExt()&&!cropSavePending(i)){
      const out=withExtName(it.name,cropFmtExt());
      const dir=manifest.dirs[it.dir_index]||"";
      outDN=`${dir}|${out}`;
      cropDispatch(i,{sel:[],rotate:ROT_OPS[c.quarters],format:cropFmtName(),quality:cropQuality()},out);
      statusEl.textContent=`Converting ${dir?dir+"/"+out:out} to ${cropFmtExt().toUpperCase()}...`;
    }
  }
  // History caches the image being left — path = the (possibly just
  // dispatched) output name, pixels+rotation restored on the way back.
  // `rewritten` marks entries whose file the saver rewrote: rotation and
  // crops are baked into the new file, so going Back must fetch it fresh
  // (quarters=0, no stale pixel cache) rather than restore pre-save state.
  if(it&&!it.removed&&c.bmp){
    c.hist.push({dirName:c.justSavedDN||outDN||(c.dirName||cropDirName(i)),
      quarters:c.quarters,key:c.key,rewritten:!!(c.justSavedDN||outDN)});
    c.justSavedDN=null;
    if(c.hist.length>200)c.hist.shift();
  }
  const pos=i>=0?i:c.idx;
  const nxt=crop.all?(pos<0?cropFirstLive():cropNextLive(pos)):-1;
  if(nxt<0){cropEndAdvance();return}
  cropLoad(nxt,{});
}
function cropEndAdvance(){
  const c=crop;if(!c)return;
  if(!crop.all){exitCrop();return}
  if(liveItems()===0){
    statusEl.textContent=scanEnded?"No images remaining":"Waiting for directory scan…";
    scheduleDraw();return;
  }
  if(!scanEnded){statusEl.textContent="Waiting for directory scan…";scheduleDraw();return}
  c.done=true;statusEl.textContent="All images processed";scheduleDraw();
}
function cropBack(){
  const c=crop;if(!c||view!=="crop")return;
  c.escLeft=0;
  const cur=cropResolveIdx(),pos=cur>=0?cur:c.idx;
  let prev=pos>=0?cropPrevStrict(pos):-1;
  if(prev<0)prev=cropLastLive();   // wrap, like files[len-1] at index 0
  if(c.hist.length&&crop.all){
    const e=c.hist.pop();
    if(prev>=0&&cropDirName(prev)===e.dirName){
      // Rewritten files reload fresh: the saver baked rotation+crop in.
      cropLoad(prev,e.rewritten?{quarters:0}:{quarters:e.quarters,cacheKey:e.key});
      return;
    }
    // Path mismatch (list changed) — entry discarded, fresh load below.
  }
  if(prev>=0){cropLoad(prev,{});return}
}
function cropSave(){
  const c=crop;if(!c||view!=="crop")return;
  c.escLeft=0;
  const i=cropResolveIdx();
  const it=i>=0?items[i]:null;
  if(c.state!=="ready"||!c.bmp){statusEl.textContent="Image not loaded";return}
  if(!it||it.removed){statusEl.textContent="No image selected";return}
  const sels=c.sels.map(r=>selToWire(r,c)).filter(Boolean);
  if(c.sels.length&&!sels.length){statusEl.textContent="Selections too small";return}
  const ext=cropFmtExt(),out=withExtName(it.name,ext);
  const dir=manifest.dirs[it.dir_index]||"";
  cropDispatch(i,{sel:sels,rotate:ROT_OPS[c.quarters],format:cropFmtName(),quality:cropQuality()},out);
  c.sels=[];c.drag=null;c.previewOn=false;c.previewBmp=null;
  // crop_selections rewrites files[current] to the output BEFORE
  // advancing — the history entry therefore names the output file.
  c.justSavedDN=`${dir}|${out}`;
  cropAdvanceInner(false);   // resave-check sees the pending save and skips
  statusEl.textContent=`Saving ${dir?dir+"/"+out:out} in background...`;
}
function cropDelete(){
  const c=crop;if(!c||view!=="crop")return;
  const i=cropResolveIdx();
  const it=i>=0?items[i]:null;
  if(!it||it.removed){statusEl.textContent="No image selected";return}
  c.escLeft=0;
  const tag=nextTag(),key=itemKey(i);
  pendingActions.set(tag,{kind:"delete",at:Date.now(),queued:false,ids:[it.id],key});
  it.removed=true;thumbs.delete(it.id);
  const p=cropPathOf(i);
  dataWs.send(frame(CL_ACTION,0,str(JSON.stringify({tag,kind:"delete",id:it.id,
    sig:it.sig,path:p}))));
  statusEl.textContent=manifest&&manifest.force_delete?
    `Deleting ${p} in background...`:`Moving ${p} to .imagecropper-trash in background...`;
  c.sels=[];c.drag=null;c.previewOn=false;c.previewBmp=null;
  cropSync();
}
function cropRotate(cw){
  const c=crop;if(!c||view!=="crop"||c.state!=="ready"||!c.bmp)return;
  c.quarters=(c.quarters+(cw?1:3))%4;
  c.sels=[];c.drag=null;c.previewOn=false;c.previewBmp=null;
  c.bmp=rotateBitmap90(c.bmp,cw);
  scheduleDraw();
}
function cropSelectAll(){
  const c=crop;if(!c||view!=="crop"||c.state!=="ready"||!c.bmp)return;
  c.sels.push({x0:0,y0:0,x1:c.bmp.width,y1:c.bmp.height});
  statusEl.textContent="Selected entire image";
  scheduleDraw();
}
function cropFull(axis){
  const c=crop;if(!c||view!=="crop"||c.state!=="ready"||!c.bmp||!c.sels.length)return;
  const s=c.sels[c.sels.length-1];
  if(axis==="h"){s.y0=0;s.y1=c.bmp.height;statusEl.textContent="Selection expanded to full height"}
  else{s.x0=0;s.x1=c.bmp.width;statusEl.textContent="Selection expanded to full width"}
  scheduleDraw();
}

// ---- session lifecycle ----
function enterCrop(scope){
  if(!manifest||view==="crop")return;
  fsMode=false;
  const single=!!(scope&&scope.idx!=null&&scope.idx>=0);
  view="crop";
  crop={all:!single,singleIdx:single?scope.idx:-1,
    idx:-1,key:null,dirName:null,
    bmp:null,natW:0,natH:0,quarters:0,
    sels:[],state:"empty",failMsg:"",
    hist:[],escLeft:0,done:false,justSavedDN:null,
    previewOn:false,previewBmp:null,
    drag:null,arrows:new Set(),
    fetchSeq:0,
    stats:{conv:{files:0,orig:0,neu:0,min:null,max:null},delFiles:0,delBytes:0},
    hitBtns:[]};
  topEl.style.display="none";hudEl.style.display="none";fsBar.style.display="none";
  const start=single?crop.singleIdx:cropFirstLive();
  if(start>=0)cropLoad(start,{});
  startCropLoop();
  scheduleDraw();
}
function exitCrop(){
  if(view!=="crop")return;
  view="album";crop=null;statusEl.textContent="";
  topEl.style.display="";hudEl.style.display="";fsBar.style.display=fsMode?"flex":"none";
  layoutDirty=true;scheduleDraw();
}

// ---- pointer ----
function cropPointerDown(px,py,keepExisting){
  const c=crop;if(!c||c.previewOn||c.state!=="ready"||!c.bmp)return;
  const m=cropMetrics(c.bmp.width,c.bmp.height);
  // Handles win over a new selection (desktop pointer_over_handle).
  // egui interact gives the last-painted widget priority — selections
  // and handles are both registered in order, so hit-test in reverse.
  for(let i=c.sels.length-1;i>=0;i--){
    const sr=selScreenRect(c.sels[i],m);
    for(let h=7;h>=0;h--){
      const hr=handleRectOf(sr,h);
      if(px>=hr.x&&px<hr.x+hr.w&&py>=hr.y&&py<hr.y+hr.h){
        c.drag={type:"handle",h,si:i,
          orig:{x0:c.sels[i].x0,y0:c.sels[i].y0,x1:c.sels[i].x1,y1:c.sels[i].y1},
          sx:clamp((px-m.ox)/m.s,0,c.bmp.width),sy:clamp((py-m.oy)/m.s,0,c.bmp.height)};
        return;
      }
    }
  }
  // New selection: the rect is created on first move — egui's
  // drag_started only fires once the pointer actually travels, so a
  // plain click must not leave a degenerate 1px selection behind.
  const ix=clamp((px-m.ox)/m.s,0,c.bmp.width),iy=clamp((py-m.oy)/m.s,0,c.bmp.height);
  c.drag={type:"new",ax:ix,ay:iy,keep:keepExisting,started:false};
  scheduleDraw();
}
function cropPointerMove(px,py){
  const c=crop;if(!c||!c.drag||c.state!=="ready"||!c.bmp)return;
  const m=cropMetrics(c.bmp.width,c.bmp.height);
  const ix=clamp((px-m.ox)/m.s,0,c.bmp.width),iy=clamp((py-m.oy)/m.s,0,c.bmp.height);
  if(c.drag.type==="new"){
    const r=selFromPoints(c.drag.ax,c.drag.ay,ix,iy,c.bmp.width,c.bmp.height);
    if(!c.drag.started){c.drag.started=true;if(!c.drag.keep)c.sels=[];c.sels.push(r)}
    else{const s=c.sels[c.sels.length-1];
      if(s){s.x0=r.x0;s.y0=r.y0;s.x1=r.x1;s.y1=r.y1}}
  }else{
    c.sels[c.drag.si]=selAdjusted(c.drag.orig,c.drag.h,
      ix-c.drag.sx,iy-c.drag.sy,c.bmp.width,c.bmp.height);
  }
  scheduleDraw();
}

// ---- keyboard ----
function cropKey(e){
  const c=crop;if(!c)return;
  const k=e.key,lk=k.toLowerCase();
  // Arrows are key_down in the desktop UI (held = continuous nudge);
  // everything else is key_pressed — auto-repeat must not re-fire.
  if(k.startsWith("Arrow")){c.arrows.add(k);e.preventDefault();scheduleDraw();return}
  if(e.repeat)return;
  if(k==="Escape"){
    e.preventDefault();
    if(c.sels.length){
      c.sels=[];c.drag=null;c.previewOn=false;c.previewBmp=null;c.escLeft=0;
      statusEl.textContent="Selection cleared";
    }else{
      const pend=cropPendingCount();
      if(pend===0){exitCrop();return}
      c.escLeft++;
      const rem=3-c.escLeft;
      if(rem<=0){exitCrop();return}
      statusEl.textContent=`Saving in progress! Press ESC ${rem} more times to force exit.`;
    }
    scheduleDraw();return;
  }
  // Shift is allowed (R+shift = CCW); ctrl/meta/alt suppress the binding.
  const plain=!e.ctrlKey&&!e.metaKey&&!e.altKey;
  if(k==="Enter"){e.preventDefault();c.escLeft=0;cropSave()}
  else if(k===" "){e.preventDefault();c.escLeft=0;cropAdvance()}
  else if(lk==="s"&&plain){e.preventDefault();c.escLeft=0;
    const i=cropResolveIdx(),p=i>=0?cropPathOf(i):"";
    if(p)statusEl.textContent=`Skipped ${p}`;
    cropAdvanceInner(true)}
  else if(lk==="a"&&plain){e.preventDefault();c.escLeft=0;cropSelectAll()}
  else if(lk==="h"&&plain){e.preventDefault();c.escLeft=0;cropFull("h")}
  else if(lk==="w"&&plain){e.preventDefault();c.escLeft=0;cropFull("w")}
  else if(k==="Backspace"){e.preventDefault();c.escLeft=0;cropBack()}
  else if(k==="Delete"){e.preventDefault();c.escLeft=0;cropDelete()}
  else if(lk==="r"&&plain){e.preventDefault();cropRotate(!e.shiftKey)}
  else if(lk==="p"&&plain){
    e.preventDefault();
    if(c.sels.length&&!c.previewOn){
      c.previewOn=true;c.previewBmp=cropMakePreview();
    }
  }
  scheduleDraw();
}

// ---- drawing ----
function drawCrop(){
  const W=canvas.width,H=canvas.height,c=crop;
  ctx.fillStyle="#000";ctx.fillRect(0,0,W,H);
  if(!c)return;
  c.hitBtns=[];
  const live=liveItems();
  // Empty / completed screens replace the whole view (desktop early return).
  if(crop.all&&live===0){
    if(scanEnded){
      cropText(W/2,H/2-60,"center","middle","No images found",24,"sans-serif","#fff");
      cropDrawButton(W/2,H/2+10,"Quit",()=>exitCrop());
    }else{
      cropText(W/2,H/2,"center","middle","Scanning for images…",24,"sans-serif","#fff");
    }
    return;
  }
  if(crop.all&&c.done){
    const pend=cropPendingCount();
    cropText(W/2,H/2-80,"center","middle","All images processed!",24,"sans-serif","#fff");
    let y=H/2-30;
    if(pend>0){cropText(W/2,y,"center","top",`Processing ${pend} images...`,14,"sans-serif","#fff");y+=26}
    cropText(W/2,y,"center","top",cropConvSummary(),14,"sans-serif","#fff");y+=24;
    cropText(W/2,y,"center","top",cropDelSummary(),14,"sans-serif","#fff");y+=48;
    cropDrawButton(W/2,y,"Start Over",()=>{
      c.done=false;c.hist=[];c.escLeft=0;
      const f=cropFirstLive();if(f>=0)cropLoad(f,{});scheduleDraw();
    });
    cropDrawButton(W/2,y+44,"Quit",()=>exitCrop());
    return;
  }

  const cur=cropResolveIdx(),di=cur>=0?cur:c.idx;
  const dit=di>=0?items[di]:null;
  const showBmp=c.previewOn&&c.previewBmp?c.previewBmp:
    (c.state==="ready"?c.bmp:null);
  if(showBmp){
    const m=cropMetrics(showBmp.width,showBmp.height);
    ctx.drawImage(showBmp,m.ox,m.oy,showBmp.width*m.s,showBmp.height*m.s);
    if(c.previewOn&&c.previewBmp){
      // response.rect.left_top + (10,10) — window corner, not image corner.
      cropText(10*devicePixelRatio,10*devicePixelRatio,"left","top","PREVIEW MODE",20,"sans-serif","#ff0");
    }else if(c.state==="ready"&&c.bmp){
      // selections + handles (displayed space — same metrics as the image)
      c.sels.forEach((r,i)=>{
        const sr=selScreenRect(r,m),col=selColor(i);
        ctx.fillStyle=`rgba(255,255,255,${24/255})`;   // alpha 24/255
        ctx.fillRect(sr.x0,sr.y0,sr.x1-sr.x0,sr.y1-sr.y0);
        ctx.strokeStyle=col;ctx.lineWidth=2*devicePixelRatio;
        ctx.strokeRect(sr.x0,sr.y0,sr.x1-sr.x0,sr.y1-sr.y0);
        for(let h=0;h<8;h++){
          const hr=handleRectOf(sr,h);
          ctx.fillStyle=col.replace("rgb","rgba").replace(")",`,${160/255})`);
          cropRR(hr.x,hr.y,hr.w,hr.h,2*devicePixelRatio);ctx.fill();
        }
      });
    }
  }else{
    const failed=c.state==="failed";
    cropText(W/2,H/2,"center","middle",failed?"Failed to load":"Loading...",
      24,"sans-serif",failed?"#ffaaaa":"#fff");
  }

  // "Saving: names" — pending crop/resave saves (saver.pending_saves).
  const saves=[...pendingActions.values()].filter(a=>a.kind==="crop");
  if(saves.length){
    const names=saves.map(a=>a.outName).filter(Boolean);
    const text=saves.length<=3?`Saving: ${names.join(", ")||saves.length+" image(s)"}`
      :`Saving ${saves.length} images...`;
    cropText(W-12*devicePixelRatio,H-40*devicePixelRatio,"right","bottom",
      text,16,"sans-serif","#ff0");
  }
  cropText(12*devicePixelRatio,H-12*devicePixelRatio,"left","bottom",
    statusEl.textContent||"",16,"monospace","#fff");
  cropText(W-12*devicePixelRatio,H-12*devicePixelRatio,"right","bottom",
    CROP_HELP,16,"monospace","#c8c8c8");
  // Top line: name (size) — Image i of n
  if(dit){
    const o=cropOrdinal(di);
    const size=dit.bytes?fmtSize(dit.bytes):"?";
    cropText(12*devicePixelRatio,12*devicePixelRatio,"left","top",
      `${dit.name} (${size}) — Image ${o.n} of ${o.tot}`,20,"sans-serif","#fff");
  }else{
    cropText(12*devicePixelRatio,12*devicePixelRatio,"left","top","No image",20,"sans-serif","#fff");
  }
}
// Centered button for the end screens: registers a hit rect in
// c.hitBtns (device px) and draws it.
function cropDrawButton(cx,top,label,fn){
  const dpr2=devicePixelRatio;
  ctx.font=`${14*dpr2}px sans-serif`;
  const tw=ctx.measureText(label).width+24*dpr2,th=30*dpr2;
  const x=cx-tw/2,y=top;
  if(crop)crop.hitBtns.push({x,y,w:tw,h:th,fn});
  ctx.fillStyle="rgba(60,60,60,0.9)";cropRR(x,y,tw,th,4*dpr2);ctx.fill();
  ctx.strokeStyle="rgba(255,255,255,0.35)";ctx.lineWidth=dpr2;
  cropRR(x,y,tw,th,4*dpr2);ctx.stroke();
  ctx.fillStyle="#fff";ctx.textBaseline="middle";
  ctx.fillText(label,x+12*dpr2,y+th/2);
}
function cropClickDevice(px,py){
  const c=crop;if(!c)return false;
  for(const b of c.hitBtns)
    if(px>=b.x&&px<b.x+b.w&&py>=b.y&&py<b.y+b.h){b.fn();return true}
  return false;
}
// Arrow-key selection nudge: 2 image px per frame while held
// (ARROW_MOVE_STEP, canvas.handle_arrow_movement).
let cropArrowRAF=false;
function cropArrowLoop(){
  if(view!=="crop"){cropArrowRAF=false;return}
  const c=crop;
  if(c&&c.state==="ready"&&c.bmp&&c.arrows.size&&c.sels.length){
    let dx=0,dy=0;
    if(c.arrows.has("ArrowLeft"))dx-=2;
    if(c.arrows.has("ArrowRight"))dx+=2;
    if(c.arrows.has("ArrowUp"))dy-=2;
    if(c.arrows.has("ArrowDown"))dy+=2;
    if(dx||dy)for(const s of c.sels){
      // translate + clamp_within (Selection::translate)
      s.x0=clamp(s.x0+dx,0,c.bmp.width);s.x1=clamp(s.x1+dx,0,c.bmp.width);
      s.y0=clamp(s.y0+dy,0,c.bmp.height);s.y1=clamp(s.y1+dy,0,c.bmp.height);
      if(s.x1<=s.x0){s.x1=Math.min(s.x0+1,c.bmp.width);s.x0=Math.max(s.x1-1,0)}
      if(s.y1<=s.y0){s.y1=Math.min(s.y0+1,c.bmp.height);s.y0=Math.max(s.y1-1,0)}
    }
    scheduleDraw();
  }
  requestAnimationFrame(cropArrowLoop);
}
function startCropLoop(){if(!cropArrowRAF){cropArrowRAF=true;requestAnimationFrame(cropArrowLoop)}}

// ---- boot() ----
boot().catch(e=>{
  // A socket-close already scheduled a reload — don't prompt on top of it.
  if(reloading)return;
  // WS upgrade refused — most likely auth (--auth=token / -p password).
  statusEl.textContent="connect failed — "+e;
  const t=prompt("Connection refused — enter the server token/password to retry:");
  if(t!=null&&t!==""){
    const u=new URL(location.href);u.searchParams.set("token",t);location.href=u;
  }
});
