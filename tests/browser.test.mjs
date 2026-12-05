import test from 'node:test';
import assert from 'node:assert/strict';
import { tools, validateCall, toolResult } from '../src/tools.mjs';
import { browserUrl, BrowserController } from '../src/browser-controller.mjs';
import { annotatePng, decodePng, encodePng, fitPng } from '../src/som-png.mjs';
import { chromium } from 'playwright-core';
const valid=(name,args)=>validateCall(tools.find(tool=>tool.name===name),args);

test('browser URLs cannot select local/internal files, script schemes, relative URLs or embedded credentials',()=>{
  for(const url of ['file:///C:/Windows/win.ini','javascript:alert(1)','data:text/html,test','chrome://settings','/relative','https://user:secret@example.com/']) assert.throws(()=>browserUrl(url));
  assert.equal(browserUrl('about:blank'),'about:blank');assert.equal(browserUrl('https://example.com'),'https://example.com/');
});
test('browser launch rejects raw profile paths, executables, arguments and CDP endpoints',()=>{
  for(const extra of [{profile_dir:'C:/personal'},{executable:'tool.exe'},{args:['--user-data-dir=C:/personal']},{cdp:'http://localhost:9222'},{code:'return process.env'}]) assert.throws(()=>valid('browser_session',{operation:'start', connection:'isolated',...extra}));
  assert.throws(()=>valid('browser_session',{operation:'info',browser:'chrome'}));
});

test('existing Chrome is the default; isolated launch options require explicit opt-in',()=>{
  valid('browser_session',{operation:'start'});
  valid('browser_session',{operation:'start',connection:'existing',browser:'chrome'});
  for(const extra of [{headless:true},{profile:'work'},{browser:'edge'}]) {
    assert.throws(()=>valid('browser_session',{operation:'start',...extra}));
    valid('browser_session',{operation:'start',connection:'isolated',...extra});
  }
  assert.throws(()=>valid('browser_session',{operation:'info',connection:'existing'}));
});

test('existing Chrome connection failure never falls back to a new profile',async()=>{
  const bridge={userStopped:false,async request(){return {ok:true,data:{armed:true}};}};
  const controller=new BrowserController(bridge),originalConnect=chromium.connectOverCDP,originalLaunch=chromium.launch;
  let launched=false,endpoint;
  chromium.connectOverCDP=async(value,options)=>{endpoint=value;assert.equal(options.noDefaults,true);throw new Error('Chrome permission not granted');};
  chromium.launch=async()=>{launched=true;throw new Error('Must not launch');};
  try {
    const reply=await controller.request('browser_session',{operation:'start'});
    assert.equal(reply.error?.code,'CHROME_CONNECTION_REQUIRED');assert.equal(reply.error.details.fallback_opened,false);
    assert.match(endpoint,/^(chrome|ws:\/\/127\.0\.0\.1:\d+\/devtools\/browser\/[0-9a-f-]+)$/i);assert.equal(launched,false);assert.equal(controller.scoped,false);
  } finally {chromium.connectOverCDP=originalConnect;chromium.launch=originalLaunch;}
});

test('large attached-browser PNGs fit the coordinate budget without resizing the real viewport',()=>{
  const width=2000,height=1000,bpp=4,pixels=new Uint8Array(width*height*bpp);pixels.fill(255);
  const index=(500*width+1000)*bpp;pixels.set([10,20,30,255],index);
  const src=encodePng({width,height,bpp,colorType:6,pixels});const fitted=fitPng(src);
  assert.equal(fitted.width,1600);assert.equal(fitted.height,800);
  const decoded=decodePng(fitted.image);const scaled=(400*1600+800)*4;
  assert.deepEqual([...decoded.pixels.slice(scaled,scaled+4)],[10,20,30,255]);
  const small=fitPng(fitted.image);assert.equal(small.image,fitted.image);
});

test('a late presentation lease is released after timeout and cannot send browser input',async()=>{
  let finishBegin,released=0,created=0,connected=true;
  const context={setDefaultTimeout(){},setDefaultNavigationTimeout(){},on(){},async newPage(){created++;throw new Error('Late input must not run');}};
  const browser={isConnected:()=>connected,contexts:()=>[context],on(){},async close(){connected=false;}};
  const bridge={userStopped:false,child:{},generation:1,closed:false,invalidate(){throw new Error('Cleanup should succeed');},async request(method,args){
    if(method==='presentation'&&args.operation==='begin') return new Promise(resolve=>{finishBegin=resolve;});
    if(method==='presentation'&&args.operation==='end') released++;
    return {ok:true,data:{}};
  }};
  const original=chromium.connectOverCDP;chromium.connectOverCDP=async()=>browser;
  const controller=new BrowserController(bridge);
  try {
    assert.ok((await controller.request('browser_session',{operation:'start'})).ok);
    const reply=await controller.request('browser_tabs',{operation:'new',timeout_ms:100});assert.equal(reply.error?.code,'BROWSER_TIMEOUT');
    finishBegin({ok:true,data:{token:'late-token'}});
    await new Promise(resolve=>setTimeout(resolve,20));
    assert.equal(released,1);assert.equal(created,0);
  } finally {await controller.close();chromium.connectOverCDP=original;}
});
test('existing-tab calls always require a tab id and a unique structured target',()=>{
  assert.throws(()=>valid('browser_read',{operation:'text'}));
  assert.throws(()=>valid('browser_tabs',{operation:'navigate',url:'https://example.com'}));
  for(const locator of [{},{frame_id:'other'},{role:'button',selector:'button'},{selector:'button',name:'Save'},{text:'Save',nth:0}]) assert.throws(()=>valid('browser_act',{tab_id:'t',action:'click',locator}));
  assert.throws(()=>valid('browser_act',{tab_id:'t',action:'click',ref:'bref',locator:{selector:'button'}}));
  valid('browser_act',{tab_id:'t',action:'click',locator:{role:'button',name:'Save',exact:true}});
});
test('browser action contracts reject stale-coordinate bypasses, script execution and browser/global clipboard shortcuts',()=>{
  for(const action of [{action:'evaluate',code:'window.close()'},{action:'click_point',x:10,y:10},{action:'fill',locator:{selector:'input'}},{action:'press',locator:{selector:'input'},key:'Control+V'},{action:'press',locator:{selector:'input'},key:'Control+L'},{action:'click',locator:{selector:'button'},x:10}]) assert.throws(()=>valid('browser_act',{tab_id:'t',...action}));
  assert.throws(()=>valid('browser_capture',{tab_id:'t',path:'evidence.png'}));
  valid('browser_act',{tab_id:'t',action:'click_point',capture_id:'c',x:0,y:0});
});
test('browser waits and recovery notes cannot claim success with a malformed predicate or blank reconciliation',()=>{
  for(const args of [{condition:'checked',equals:'yes',locator:{selector:'input'}},{condition:'url',equals:true},{condition:'text',equals:'ready'},{condition:'url',equals:'x',locator:{selector:'input'}}]) assert.throws(()=>valid('browser_wait',{tab_id:'t',...args}));
  assert.throws(()=>valid('browser_tabs',{operation:'reconcile',tab_id:'t',recovery_note:' '}));
  assert.throws(()=>valid('browser_dialog',{operation:'dismiss',tab_id:'t',prompt_text:'text'}));
  assert.equal(toolResult({ok:true,data:{verification:'failed'}}).isError,true);
});

test('empty strings are rejected by minLength and shifted/duplicate browser shortcuts cannot bypass blocklist',()=>{
  assert.throws(()=>valid('browser_read',{tab_id:'',operation:'text'}));
  assert.throws(()=>valid('browser_act',{tab_id:'t',action:'click',locator:{selector:''}}));
  for(const key of ['Control+Shift+T','Control+Shift+V','Alt+Shift+Tab','Control+F4','Alt+F4','Control+Ctrl+A']) {
    assert.throws(()=>valid('browser_act',{tab_id:'t',action:'press',locator:{selector:'input'},key}));
  }
  valid('browser_act',{tab_id:'t',action:'press',locator:{selector:'input'},key:'Shift+Ctrl+A'});
  valid('browser_act',{tab_id:'t',action:'press',locator:{selector:'input'},key:'Shift+Enter'});
});

test('failed browser_session start resets scoped flag cleanly',async()=>{
  const bridge={userStopped:false,async request(){return {ok:true,data:{active:true}};}};
  const controller=new BrowserController(bridge);
  const originalLaunch=chromium.launch;
  chromium.launch=async()=>{throw new Error('Simulated launch failure');};
  try {
    const first=await controller.request('browser_session',{operation:'start', connection:'isolated',browser:'chrome',headless:true});
    assert.equal(first.ok,false);
    assert.equal(controller.scoped,false);
    assert.equal(controller.active,false);
    const second=await controller.request('browser_session',{operation:'start', connection:'isolated',browser:'chrome',headless:true});
    assert.notEqual(second.error?.code,'BROWSER_SESSION_EXISTS');
  } finally { chromium.launch=originalLaunch; }
});

test('browser profile, handoff, capture annotate, and click_mark contracts validate strictly',()=>{
  valid('browser_session',{operation:'start', connection:'isolated',browser:'chrome',profile:'work-test_1'});
  valid('browser_session',{operation:'list_profiles'});
  valid('browser_session',{operation:'clear_profile',profile:'work-test_1'});
  valid('browser_session',{operation:'handoff',reason:'2FA login'});
  valid('browser_session',{operation:'resume_handoff'});
  for(const bad of [
    {operation:'start', connection:'isolated',profile:'../escape'},
    {operation:'start', connection:'isolated',profile:'C:/personal'},
    {operation:'start', connection:'isolated',profile:'a',profile_dir:'C:/x'},
    {operation:'clear_profile'},
    {operation:'info',profile:'work'},
    {operation:'start', connection:'isolated',reason:'nope'}
  ]) assert.throws(()=>valid('browser_session',bad));

  valid('browser_read',{tab_id:'t',operation:'snapshot',include_text:false});
  valid('browser_capture',{tab_id:'t',annotate:true,max_marks:12});
  valid('browser_act',{tab_id:'t',action:'click_mark',capture_id:'c',mark:1,observe_after:'diff',settle_ms:100});
  for(const bad of [
    {tab_id:'t',action:'click_mark',capture_id:'c'},
    {tab_id:'t',action:'click_mark',capture_id:'c',mark:1,ref:'b1'},
    {tab_id:'t',action:'click_mark',capture_id:'c',mark:1,x:10},
    {tab_id:'t',action:'click',ref:'b1',mark:1},
    {tab_id:'t',action:'click_mark',capture_id:'c',mark:0}
  ]) assert.throws(()=>valid('browser_act',bad));
});

test('annotatePng draws crisp Set-of-Marks outlines and badge pixels onto real PNG bytes',()=>{
  const width=160, height=100, bpp=4;
  const pixels=new Uint8Array(width*height*bpp);
  pixels.fill(255);
  const src=encodePng({width,height,colorType:6,bpp,pixels});
  const out=annotatePng(src,[{mark:1,bounds:{x:30,y:40,width:60,height:24}}]);
  const decoded=decodePng(out);
  assert.equal(decoded.width,width);
  assert.equal(decoded.height,height);
  const px=(x,y)=>{const i=(y*width+x)*4; return [decoded.pixels[i],decoded.pixels[i+1],decoded.pixels[i+2]];};
  // #31A8FF outline at (30,40)
  assert.deepEqual(px(30,40),[49,168,255]);
  // #085CA7 badge fill interior inside (30, 40-19=21) -> e.g. (33,24)
  assert.deepEqual(px(33,24),[8,92,167]);
  // #FFFFFF digit '1' pixel inside badge at (gx + col*2) -> badge x=30, padX=4 => gx=34; row 0 col 2 => x=38, y=23
  assert.deepEqual(px(38,23),[255,255,255]);
});

test('v1.0 browser_act right_click, drag_point, mouse_wheel, clear, click modifiers, and editor keys validate cleanly',()=>{
  valid('browser_act',{tab_id:'t',action:'right_click',ref:'b1'});
  valid('browser_act',{tab_id:'t',action:'clear',ref:'b1'});
  assert.throws(()=>valid('browser_act',{tab_id:'t',action:'clear',ref:'b1',text:'nope'}));
  assert.throws(()=>valid('browser_act',{tab_id:'t',action:'clear'}));
  valid('browser_act',{tab_id:'t',action:'click',ref:'b1',button:'middle',count:2,modifiers:['Control','Shift']});
  valid('browser_act',{tab_id:'t',action:'drag_point',capture_id:'c1',x:20,y:30,to_x:120,to_y:160});
  valid('browser_act',{tab_id:'t',action:'mouse_wheel',delta_y:240});
  valid('browser_act',{tab_id:'t',action:'mouse_wheel',capture_id:'c1',x:100,y:120,delta_x:0,delta_y:-180});
  for(const key of ['Up','Down','Left','Right','ArrowDown','Control+Slash','Shift+Period','Control+BracketRight']) {
    valid('browser_act',{tab_id:'t',action:'press',ref:'b1',key});
  }
  for(const bad of [
    {tab_id:'t',action:'drag_point',x:10,y:10,to_x:40,to_y:40},
    {tab_id:'t',action:'drag_point',capture_id:'c1',x:10,y:10},
    {tab_id:'t',action:'mouse_wheel',x:100,y:120,delta_y:120},
    {tab_id:'t',action:'mouse_wheel'},
    {tab_id:'t',action:'click',ref:'b1',modifiers:['Control','Control']},
    {tab_id:'t',action:'press',ref:'b1',key:'Control+C'},
    {tab_id:'t',action:'press',ref:'b1',key:'Control+W'}
  ]) assert.throws(()=>valid('browser_act',bad));
});

test('v1.2 browser OCR read, click_ocr, ocr_text wait, and hybrid capture contracts validate cleanly',()=>{
  valid('browser_read',{tab_id:'t',operation:'ocr',language:'auto',max_marks:100});
  valid('browser_act',{tab_id:'t',action:'click_ocr',text:'CANVAS RUN',exact:true,index:0,observe_after:'diff'});
  valid('browser_act',{tab_id:'t',action:'click_ocr',capture_id:'c1',text:'Run',exact:false});
  valid('browser_wait',{tab_id:'t',condition:'ocr_text',equals:'Loaded',exact:false,language:'auto'});
  valid('browser_capture',{tab_id:'t',annotate:true,include_ocr:true,language:'auto'});

  for(const badRead of [
    {tab_id:'t',operation:'snapshot',max_marks:50},
    {tab_id:'t',operation:'text',language:'en-US'},
    {tab_id:'t',operation:'ocr',include_text:false}
  ]) assert.throws(()=>valid('browser_read',badRead));

  for(const badAct of [
    {tab_id:'t',action:'click_ocr'},
    {tab_id:'t',action:'click_ocr',text:'Run',ref:'b1'},
    {tab_id:'t',action:'click_ocr',text:'Run',locator:{selector:'#cv'}},
    {tab_id:'t',action:'click',ref:'b1',index:0}
  ]) assert.throws(()=>valid('browser_act',badAct));

  assert.throws(()=>valid('browser_wait',{tab_id:'t',condition:'ocr_text',equals:'Loaded',locator:{selector:'#cv'}}));
  assert.throws(()=>valid('browser_capture',{tab_id:'t',include_ocr:true}));
});

test('chrome_profile, list_chrome_profiles, and pooled CDP connection reuse across sessions work cleanly',async()=>{
  valid('browser_session',{operation:'list_chrome_profiles'});
  valid('browser_session',{operation:'start',chrome_profile:'Profile 1'});
  valid('browser_session',{operation:'start',connection:'existing',chrome_profile:'vanduc141224@gmail.com'});
  assert.throws(()=>valid('browser_session',{operation:'start',connection:'isolated',chrome_profile:'Profile 1'}));
  assert.throws(()=>valid('browser_session',{operation:'info',chrome_profile:'Profile 1'}));

  let connects=0,closedBrowser=0,connected=true;
  const context={setDefaultTimeout(){},setDefaultNavigationTimeout(){},pages:()=>[],on(){},off(){}};
  const browser={isConnected:()=>connected,contexts:()=>[context],on(){},off(){},async close(){closedBrowser++;connected=false;}};
  const bridge={userStopped:false,closed:false,async request(){return {ok:true,data:{}};}};
  const original=chromium.connectOverCDP;
  chromium.connectOverCDP=async()=>{connects++;return browser;};
  const controller=new BrowserController(bridge);
  try {
    const s1=await controller.request('browser_session',{operation:'start'});
    assert.equal(s1.ok,true);assert.equal(s1.data.reused_connection,false);assert.equal(connects,1);
    const e1=await controller.request('browser_session',{operation:'end'});
    assert.equal(e1.ok,true);assert.equal(e1.data.active,false);assert.equal(closedBrowser,0);
    const s2=await controller.request('browser_session',{operation:'start'});
    assert.equal(s2.ok,true);assert.equal(s2.data.reused_connection,true);assert.equal(connects,1);
    await controller.close({shutdown:true});
    assert.equal(closedBrowser,1);
  } finally {chromium.connectOverCDP=original;}
});

test('v1.3 browser virtual paste, select_text, tree/iframe snapshot, claim_tab fail-closed, and mark_deliverable preserve user/deliverable tabs', async () => {
  valid('browser_read', { tab_id: 't', operation: 'snapshot', format: 'tree', include_iframes: true, include_text: false });
  assert.throws(() => valid('browser_read', { tab_id: 't', operation: 'text', format: 'tree' }));
  assert.throws(() => valid('browser_read', { tab_id: 't', operation: 'ocr', include_iframes: true }));

  valid('browser_act', { tab_id: 't', action: 'paste', ref: 'b1', text: 'Rich text', html: '<strong>Rich</strong> text' });
  valid('browser_act', { tab_id: 't', action: 'select_text', ref: 'b1', text: 'world', prefix: 'hello ', suffix: '!' });
  for (const bad of [
    { tab_id: 't', action: 'paste', ref: 'b1' },
    { tab_id: 't', action: 'fill', ref: 'b1', text: 'x', html: '<b>x</b>' },
    { tab_id: 't', action: 'select_text', ref: 'b1', text: '' },
    { tab_id: 't', action: 'click', ref: 'b1', prefix: 'a' }
  ]) assert.throws(() => valid('browser_act', bad));

  valid('browser_tabs', { operation: 'list_user_tabs' });
  valid('browser_tabs', { operation: 'claim_tab', candidate_id: 'utab-1', expected_url: 'https://example.com/doc', expected_title: 'My Doc' });
  valid('browser_tabs', { operation: 'mark_deliverable', tab_id: 'tab-1', keep_open: true });
  for (const badTab of [
    { operation: 'list_user_tabs', tab_id: 'tab-1' },
    { operation: 'claim_tab', candidate_id: 'utab-1', expected_url: 'https://example.com/doc' },
    { operation: 'info', tab_id: 'tab-1', keep_open: true }
  ]) assert.throws(() => valid('browser_tabs', badTab));

  const makeMockPage = (url, title) => {
    let closed = false;
    return {
      url: () => url,
      title: async () => title,
      isClosed: () => closed,
      async close() { closed = true; },
      async goto(nextUrl) { url = nextUrl; },
      async evaluate() { return { wx: 0, wy: 0, ww: 1000, wh: 800, title }; },
      context: () => context,
      on() {}, once() {}, removeListener() {}
    };
  };
  const userPage = makeMockPage('https://example.com/dashboard', 'User Dashboard');
  const tempWorkPage = makeMockPage('about:blank', 'Temp');
  const deliverablePage = makeMockPage('about:blank', 'Report');
  let newIdx = 0;
  const newPages = [tempWorkPage, deliverablePage];
  const context = {
    setDefaultTimeout() {}, setDefaultNavigationTimeout() {},
    pages: () => [userPage],
    async newPage() { return newPages[newIdx++]; },
    async newCDPSession() { return { on() {}, async send() {}, async detach() {} }; },
    on() {}, off() {}
  };
  let connected = true;
  const browser = { isConnected: () => connected, contexts: () => [context], on() {}, off() {}, async close() { connected = false; } };
  const bridge = { userStopped: false, closed: false, async request() { return { ok: true, data: {} }; } };
  const original = chromium.connectOverCDP;
  chromium.connectOverCDP = async () => browser;
  const controller = new BrowserController(bridge);
  try {
    assert.equal((await controller.request('browser_session', { operation: 'start' })).ok, true);
    const listed = await controller.request('browser_tabs', { operation: 'list_user_tabs' });
    assert.equal(listed.ok, true);
    assert.equal(listed.data.user_tabs.length, 1);
    const cid = listed.data.user_tabs[0].candidate_id;

    const mismatch = await controller.request('browser_tabs', { operation: 'claim_tab', candidate_id: cid, expected_url: 'https://example.com/dashboard', expected_title: 'Wrong Title' });
    assert.equal(mismatch.ok, false);
    assert.equal(mismatch.error.code, 'CLAIM_MISMATCH');

    const claimed = await controller.request('browser_tabs', { operation: 'claim_tab', candidate_id: cid, expected_url: 'https://example.com/dashboard', expected_title: 'User Dashboard' });
    assert.equal(claimed.ok, true);
    assert.equal(claimed.data.claimed_user_tab, true);

    const tTemp = await controller.request('browser_tabs', { operation: 'new', url: 'https://example.com/temp' });
    const tDeliv = await controller.request('browser_tabs', { operation: 'new', url: 'https://example.com/report' });
    await controller.request('browser_tabs', { operation: 'mark_deliverable', tab_id: tDeliv.data.tab_id });
    assert.ok(tTemp.ok && tDeliv.ok);

    await controller.request('browser_session', { operation: 'end' });
    assert.equal(userPage.isClosed(), false, 'Claimed user tab must never be closed on session end');
    assert.equal(deliverablePage.isClosed(), false, 'Deliverable tab must remain open on session end');
    assert.equal(tempWorkPage.isClosed(), true, 'Temporary agent work tab must close on session end');
  } finally {
    chromium.connectOverCDP = original;
  }
});
