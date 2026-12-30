"use strict";var __create=Object.create;var __defProp=Object.defineProperty;var __getOwnPropDesc=Object.getOwnPropertyDescriptor;var __getOwnPropNames=Object.getOwnPropertyNames;var __getProtoOf=Object.getPrototypeOf,__hasOwnProp=Object.prototype.hasOwnProperty;var __export=(target,all)=>{for(var name in all)__defProp(target,name,{get:all[name],enumerable:!0})},__copyProps=(to,from,except,desc)=>{if(from&&typeof from=="object"||typeof from=="function")for(let key of __getOwnPropNames(from))!__hasOwnProp.call(to,key)&&key!==except&&__defProp(to,key,{get:()=>from[key],enumerable:!(desc=__getOwnPropDesc(from,key))||desc.enumerable});return to};var __toESM=(mod,isNodeMode,target)=>(target=mod!=null?__create(__getProtoOf(mod)):{},__copyProps(isNodeMode||!mod||!mod.__esModule?__defProp(target,"default",{value:mod,enumerable:!0}):target,mod)),__toCommonJS=mod=>__copyProps(__defProp({},"__esModule",{value:!0}),mod);var extension_exports={};__export(extension_exports,{activate:()=>activate,deactivate:()=>deactivate,resolveBinary:()=>resolveBinary});module.exports=__toCommonJS(extension_exports);var vscode8=__toESM(require("vscode")),fs5=__toESM(require("fs")),http2=__toESM(require("http")),https3=__toESM(require("https")),os2=__toESM(require("os")),path8=__toESM(require("path"));var import_child_process=require("child_process"),import_url=require("url");var CRLF_SEP=Buffer.from(`\r
\r
`,"ascii"),LF_SEP=Buffer.from(`

`,"ascii");function encodeMessage(payload){let body=Buffer.from(JSON.stringify(payload),"utf8"),header=Buffer.from(`Content-Length: ${body.length}\r
\r
`,"ascii");return Buffer.concat([header,body])}var MessageReader=class{buffer=Buffer.alloc(0);expectedBodyLength=null;maxBytes;onMessage;onError;constructor(options={}){this.maxBytes=options.maxMessageBytes??67108864,this.onMessage=options.onMessage,this.onError=options.onError}push(chunk){let incoming=typeof chunk=="string"?Buffer.from(chunk,"utf8"):Buffer.isBuffer(chunk)?chunk:Buffer.from(chunk.buffer,chunk.byteOffset,chunk.byteLength);incoming.length>0&&(this.buffer=this.buffer.length===0?incoming:Buffer.concat([this.buffer,incoming]));let decoded=[];for(;;){if(this.expectedBodyLength===null){let leading=0;for(;leading<this.buffer.length&&(this.buffer[leading]===13||this.buffer[leading]===10);)leading+=1;if(leading>0&&(this.buffer=this.buffer.subarray(leading)),this.buffer.length===0)break;let crlfIdx=this.buffer.indexOf(CRLF_SEP),lfIdx=this.buffer.indexOf(LF_SEP),sepIdx=-1,sepLen=0;if(crlfIdx!==-1&&(lfIdx===-1||crlfIdx<lfIdx)?(sepIdx=crlfIdx,sepLen=4):lfIdx!==-1&&(sepIdx=lfIdx,sepLen=2),sepIdx===-1){this.buffer.length>64*1024&&this.fail(new Error("JSON-RPC header block exceeded 64 KiB without terminator"));break}let headerText=this.buffer.subarray(0,sepIdx).toString("ascii");this.buffer=this.buffer.subarray(sepIdx+sepLen);let contentLength=parseContentLength(headerText);if(contentLength===null){this.fail(new Error(`Missing or invalid Content-Length header: ${JSON.stringify(headerText)}`));break}if(contentLength>this.maxBytes){this.fail(new Error(`JSON-RPC message length ${contentLength} exceeds maximum allowed (${this.maxBytes} bytes)`));break}this.expectedBodyLength=contentLength}if(this.buffer.length<this.expectedBodyLength)break;let bodySlice=this.buffer.subarray(0,this.expectedBodyLength);this.buffer=this.buffer.subarray(this.expectedBodyLength),this.expectedBodyLength=null;try{let parsed=JSON.parse(bodySlice.toString("utf8"));decoded.push(parsed),this.onMessage?.(parsed)}catch(err){let error=err instanceof Error?err:new Error(String(err));this.fail(new Error(`Invalid JSON-RPC payload: ${error.message}`));break}}return decoded}get pendingBytes(){return this.buffer.length}reset(){this.buffer=Buffer.alloc(0),this.expectedBodyLength=null}fail(err){if(this.reset(),this.onError)this.onError(err);else throw err}};function parseContentLength(headerBlock){let contentLength=null,lines=headerBlock.split(/\r?\n/);for(let rawLine of lines){let line=rawLine.trim();if(!line)continue;let colon=line.indexOf(":");if(colon===-1)continue;let name=line.slice(0,colon).trim().toLowerCase(),value=line.slice(colon+1).trim();if(name==="content-length"){if(!/^\d+$/.test(value))return null;let parsed=Number.parseInt(value,10);if(!Number.isSafeInteger(parsed)||parsed<0)return null;contentLength=parsed}}return contentLength}var DmrunLspClient=class{opts;proc=null;nextId=1;pending=new Map;pendingChanges=new Map;state="stopped";serverInfo=null;stopping=!1;constructor(opts){this.opts=opts}get currentState(){return this.state}get info(){return this.serverInfo}get isRunning(){return this.state==="running"&&this.proc!==null&&!this.proc.killed}async start(){this.proc&&await this.stop(),this.stopping=!1,this.setState("starting");let cliArgs=[...this.opts.args??[]];this.opts.dmePath&&cliArgs.push("--dme",this.opts.dmePath);for(let def of this.opts.defines??[]){let trimmed=def.trim();trimmed&&cliArgs.push("-D",trimmed)}this.log(`[lsp] spawning: ${this.opts.command} ${cliArgs.join(" ")}`.trim());let child=(0,import_child_process.spawn)(this.opts.command,cliArgs,{cwd:this.opts.cwd??this.opts.workspaceRoot,stdio:["pipe","pipe","pipe"],windowsHide:!0});this.proc=child;let reader=new MessageReader({onMessage:msg=>this.handleIncoming(msg),onError:err=>this.log(`[lsp] framing error: ${err.message}`)});child.stdout.on("data",chunk=>{reader.push(chunk)}),child.stderr.on("data",chunk=>{let text=chunk.toString("utf8").trimEnd();if(text)for(let line of text.split(/\r?\n/))this.log(`[dmrun-lsp stderr] ${line}`)});let spawnErrorPromise=new Promise((_resolve,reject)=>{child.once("error",err=>{this.log(`[lsp] process error: ${err.message}`),this.setState("error",err.message),this.rejectAllPending(err),reject(err)})});child.once("exit",(code,signal)=>{this.log(`[lsp] process exited (code=${code??"null"}, signal=${signal??"null"})`),this.clearAllDebouncedChanges();let err=new Error(`dmrun-lsp exited unexpectedly (code=${code??"null"}, signal=${signal??"null"})`);this.rejectAllPending(err),this.proc===child&&(this.proc=null),this.stopping?this.setState("stopped"):this.setState("error",`exited (${code??signal??"unknown"})`)});let rootUri=this.opts.workspaceRoot?(0,import_url.pathToFileURL)(this.opts.workspaceRoot).href:null,initOptions={};this.opts.dmePath&&(initOptions.dmePath=this.opts.dmePath),this.opts.defines&&this.opts.defines.length>0&&(initOptions.defines=this.opts.defines),this.opts.reparseMode&&(initOptions.reparseMode=this.opts.reparseMode),typeof this.opts.validateIconStates=="boolean"&&(initOptions.validateIconStates=this.opts.validateIconStates),this.opts.engineSourcePeek&&(initOptions.engineSourcePeek=this.opts.engineSourcePeek),this.opts.engineSourcePath&&(initOptions.engineSourcePath=this.opts.engineSourcePath),this.opts.locale&&(initOptions.locale=this.opts.locale);let initParams={processId:process.pid,clientInfo:{name:"vscode-dmrun",version:"0.2.4"},rootPath:this.opts.workspaceRoot??null,rootUri,workspaceFolders:this.opts.workspaceFolders??(rootUri?[{uri:rootUri,name:"workspace"}]:null),capabilities:{textDocument:{synchronization:{dynamicRegistration:!1,willSave:!1,willSaveWaitUntil:!1,didSave:!0},publishDiagnostics:{relatedInformation:!0},completion:{completionItem:{snippetSupport:!1,documentationFormat:["markdown","plaintext"]}},hover:{contentFormat:["markdown","plaintext"]},definition:{},documentSymbol:{hierarchicalDocumentSymbolSupport:!0}},workspace:{symbol:{}}}};Object.keys(initOptions).length>0&&(initParams.initializationOptions=initOptions);let initResult=await Promise.race([this.sendRequest("initialize",initParams,void 0,this.opts.requestTimeoutMs??3e4),spawnErrorPromise]);return this.serverInfo=initResult?.serverInfo??null,this.sendNotification("initialized",{}),this.setState("running",this.serverInfo?.version),this.log(`[lsp] ready: ${this.serverInfo?.name??"dmrun-lsp"} ${this.serverInfo?.version??""}`.trim()),initResult??{}}async stop(){this.stopping=!0,this.clearAllDebouncedChanges();let child=this.proc;if(!child){this.setState("stopped");return}try{await this.sendRequest("shutdown",null,void 0,2e3),this.sendNotification("exit")}catch{}await new Promise(resolve2=>{let settled=!1,done=()=>{settled||(settled=!0,resolve2())};if(child.exitCode!==null||child.killed){done();return}let killTimer=setTimeout(()=>{try{child.kill("SIGKILL")}catch{}done()},1e3);child.once("exit",()=>{clearTimeout(killTimer),done()});try{child.stdin.end()}catch{}}),this.proc===child&&(this.proc=null),this.rejectAllPending(new Error("LSP client stopped")),this.setState("stopped")}didOpen(uri,languageId,version,text){this.isRunning&&(this.cancelPendingChange(uri),this.sendNotification("textDocument/didOpen",{textDocument:{uri,languageId,version,text}}))}didChange(uri,version,fullText){if(!this.isRunning)return;let delay=this.opts.changeDebounceMs??120;if(delay<=0){this.sendNotification("textDocument/didChange",{textDocument:{uri,version},contentChanges:[{text:fullText}]});return}this.cancelPendingChange(uri);let timer=setTimeout(()=>{this.pendingChanges.delete(uri),this.isRunning&&this.sendNotification("textDocument/didChange",{textDocument:{uri,version},contentChanges:[{text:fullText}]})},delay);this.pendingChanges.set(uri,{uri,version,text:fullText,timer})}didSave(uri,text){if(!this.isRunning)return;this.cancelPendingChange(uri);let params={textDocument:{uri}};typeof text=="string"&&(params.text=text),this.sendNotification("textDocument/didSave",params)}didClose(uri){this.isRunning&&(this.cancelPendingChange(uri),this.sendNotification("textDocument/didClose",{textDocument:{uri}}))}flushPendingChanges(uri){if(!this.isRunning){this.clearAllDebouncedChanges();return}if(uri){let item=this.pendingChanges.get(uri);item&&(clearTimeout(item.timer),this.pendingChanges.delete(uri),this.sendNotification("textDocument/didChange",{textDocument:{uri:item.uri,version:item.version},contentChanges:[{text:item.text}]}));return}for(let[key,item]of this.pendingChanges.entries())clearTimeout(item.timer),this.pendingChanges.delete(key),this.sendNotification("textDocument/didChange",{textDocument:{uri:item.uri,version:item.version},contentChanges:[{text:item.text}]})}async definition(uri,line,character,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("textDocument/definition",{textDocument:{uri},position:{line,character}},token)??null):null}async hover(uri,line,character,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("textDocument/hover",{textDocument:{uri},position:{line,character}},token)??null):null}async completionList(uri,line,character,triggerCharacter,token){if(!this.isRunning)return{isIncomplete:!1,items:[]};this.flushPendingChanges(uri);let params={textDocument:{uri},position:{line,character}};triggerCharacter&&(params.context={triggerKind:2,triggerCharacter});let res=await this.sendRequest("textDocument/completion",params,token);if(Array.isArray(res))return{isIncomplete:!1,items:res};if(res&&typeof res=="object"&&Array.isArray(res.items)){let obj=res;return{isIncomplete:obj.isIncomplete===!0,items:obj.items}}return{isIncomplete:!1,items:[]}}async completion(uri,line,character,triggerCharacter,token){return(await this.completionList(uri,line,character,triggerCharacter,token)).items}async documentSymbol(uri,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/documentSymbol",{textDocument:{uri}},token);return Array.isArray(res)?res:[]}async workspaceSymbol(query,token){if(!this.isRunning)return[];let res=await this.sendRequest("workspace/symbol",{query},token);return Array.isArray(res)?res:[]}async references(uri,line,character,includeDeclaration=!0,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/references",{textDocument:{uri},position:{line,character},context:{includeDeclaration}},token);return Array.isArray(res)?res:[]}async implementation(uri,line,character,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/implementation",{textDocument:{uri},position:{line,character}},token);return Array.isArray(res)?res:[]}async typeDefinition(uri,line,character,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("textDocument/typeDefinition",{textDocument:{uri},position:{line,character}},token)??null):null}async signatureHelp(uri,line,character,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("textDocument/signatureHelp",{textDocument:{uri},position:{line,character}},token)??null):null}async prepareRename(uri,line,character,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("textDocument/prepareRename",{textDocument:{uri},position:{line,character}},token)??null):null}async rename(uri,line,character,newName,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("textDocument/rename",{textDocument:{uri},position:{line,character},newName},token)??null):null}async semanticTokensFull(uri,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/semanticTokens/full",{textDocument:{uri}},token);return Array.isArray(res?.data)?res.data:[]}async codeLens(uri,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/codeLens",{textDocument:{uri}},token);return Array.isArray(res)?res:[]}async documentLink(uri,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/documentLink",{textDocument:{uri}},token);return Array.isArray(res)?res:[]}async objectTree(params,token){if(!this.isRunning)return[];let res=await this.sendRequest("dmrun/objectTree",params,token);return Array.isArray(res)?res:[]}async typeAtPosition(uri,line,token){return this.isRunning?await this.sendRequest("dmrun/typeAtPosition",{uri,line},token)??null:null}async formatDocument(uri,options,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/formatting",{textDocument:{uri},options},token);return Array.isArray(res)?res:[]}async formatRange(uri,range,options,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/rangeFormatting",{textDocument:{uri},range,options},token);return Array.isArray(res)?res:[]}async codeAction(uri,range,diagnostics,token){if(!this.isRunning)return[];this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/codeAction",{textDocument:{uri},range,context:{diagnostics}},token);return Array.isArray(res)?res:[]}async prepareCallHierarchy(uri,line,character,token){if(!this.isRunning)return null;this.flushPendingChanges(uri);let res=await this.sendRequest("textDocument/prepareCallHierarchy",{textDocument:{uri},position:{line,character}},token);return Array.isArray(res)?res:null}async incomingCalls(item,token){if(!this.isRunning)return[];let res=await this.sendRequest("callHierarchy/incomingCalls",{item},token);return Array.isArray(res)?res:[]}async outgoingCalls(item,token){if(!this.isRunning)return[];let res=await this.sendRequest("callHierarchy/outgoingCalls",{item},token);return Array.isArray(res)?res:[]}async callGraph(uri,line,character,depth=1,token){return this.isRunning?(this.flushPendingChanges(uri),await this.sendRequest("dmrun/callGraph",{textDocument:{uri},position:{line,character},depth},token)??null):null}async unitTests(token){return this.isRunning?await this.sendRequest("dmrun/unitTests",{},token)??null:null}async findDmmPlacements(typePath,includeSubtypes=!0,limit=200,token){return this.isRunning?await this.sendRequest("dmrun/dmm/findPlacements",{typePath,includeSubtypes,limit},token)??null:null}async dmmRegion(filePath,x,y,z,width=1,height=1,token){return await this.customRequest("dmrun/dmm/region",{path:filePath,x,y,z,width,height},token)}async dmmSave(filePath,sha256,edits,pruneUnusedKeys=!0,token){return await this.customRequest("dmrun/dmm/save",{path:filePath,sha256,edits,prune_unused_keys:pruneUnusedKeys},token)}async customRequest(method,params,token,timeoutMs){return await this.sendRequest(method,params,token,timeoutMs)}sendRequest(method,params,token,timeoutMs){if(!this.proc||this.proc.killed||!this.proc.stdin.writable)return Promise.reject(new Error(`LSP server is not running (cannot send ${method})`));if(token?.isCancellationRequested)return Promise.resolve(null);let id=this.nextId++,payload={jsonrpc:"2.0",id,method};return params!==void 0&&(payload.params=params),new Promise((resolve2,reject)=>{let effectiveTimeout=timeoutMs??this.opts.requestTimeoutMs??15e3,cancelSub,cleanup=()=>{cancelSub?.dispose()},timer=setTimeout(()=>{this.pending.delete(id),cleanup(),reject(new Error(`LSP request '${method}' timed out after ${effectiveTimeout}ms`))},effectiveTimeout);this.pending.set(id,{method,resolve:value=>{clearTimeout(timer),cleanup(),resolve2(value)},reject:err=>{clearTimeout(timer),cleanup(),reject(err)},timer}),token&&(cancelSub=token.onCancellationRequested(()=>{let entry=this.pending.get(id);entry&&(this.pending.delete(id),clearTimeout(entry.timer),cleanup(),this.sendNotification("$/cancelRequest",{id}),resolve2(null))})),this.writeRaw(payload)})}sendNotification(method,params){if(!this.proc||this.proc.killed||!this.proc.stdin.writable)return;let payload={jsonrpc:"2.0",method};params!==void 0&&(payload.params=params),this.writeRaw(payload)}writeRaw(payload){if(!this.proc||!this.proc.stdin.writable)return;let trace=this.opts.traceLevel??"off";if(trace==="messages"){let kind=payload.id!==void 0?`req#${payload.id}`:"notif";this.log(`[lsp ->] ${kind} ${String(payload.method??"")}`)}else trace==="verbose"&&this.log(`[lsp ->] ${JSON.stringify(payload)}`);try{this.proc.stdin.write(encodeMessage(payload))}catch(err){let msg=err instanceof Error?err.message:String(err);this.log(`[lsp] stdin write failed: ${msg}`)}}handleIncoming(raw){if(!raw||typeof raw!="object")return;let msg=raw,trace=this.opts.traceLevel??"off";if(typeof msg.id=="number"&&!("method"in msg)){let pending=this.pending.get(msg.id);if(trace==="messages"?this.log(`[lsp <-] res#${msg.id} ${pending?.method??""} ${msg.error?"ERR":"OK"}`.trim()):trace==="verbose"&&this.log(`[lsp <-] ${JSON.stringify(msg)}`),!pending)return;if(this.pending.delete(msg.id),msg.error&&typeof msg.error=="object"){let errObj=msg.error;pending.reject(new Error(`LSP error (${errObj.code??-32e3}): ${errObj.message??"unknown error"}`))}else pending.resolve(msg.result);return}if(typeof msg.method=="string"&&(trace==="messages"?this.log(`[lsp <-] notif ${msg.method}`):trace==="verbose"&&this.log(`[lsp <-] ${JSON.stringify(msg)}`),msg.method==="textDocument/publishDiagnostics"&&msg.params&&typeof msg.params=="object")){let params=msg.params;typeof params.uri=="string"&&Array.isArray(params.diagnostics)&&this.opts.onDiagnostics?.(params)}}cancelPendingChange(uri){let existing=this.pendingChanges.get(uri);existing&&(clearTimeout(existing.timer),this.pendingChanges.delete(uri))}clearAllDebouncedChanges(){for(let item of this.pendingChanges.values())clearTimeout(item.timer);this.pendingChanges.clear()}rejectAllPending(err){for(let[id,entry]of this.pending.entries())clearTimeout(entry.timer),this.pending.delete(id),entry.reject(err)}setState(state,detail){this.state=state,this.opts.onStateChange?.(state,detail)}log(line){this.opts.onLog?.(line)}};var import_child_process2=require("child_process"),path=__toESM(require("path"));function runCliJson(bin,args,stdinJson,timeoutMs=3e4){return stdinJson===void 0?new Promise((resolve2,reject)=>{(0,import_child_process2.execFile)(bin,args,{maxBuffer:64*1024*1024,timeout:timeoutMs},(err,stdout,stderr)=>{if(err){reject(new Error(stderr?.trim()||err.message));return}try{resolve2(JSON.parse(stdout))}catch(parseErr){reject(new Error(`Invalid JSON from dmrun-lsp: ${String(parseErr)}`))}})}):new Promise((resolve2,reject)=>{let child=(0,import_child_process2.spawn)(bin,args,{stdio:["pipe","pipe","pipe"],windowsHide:!0}),chunks=[],errChunks=[],timer=setTimeout(()=>{try{child.kill("SIGKILL")}catch{}reject(new Error(`dmrun-lsp timed out after ${timeoutMs}ms`))},timeoutMs);child.stdout.on("data",d=>chunks.push(d)),child.stderr.on("data",d=>errChunks.push(d)),child.on("error",err=>{clearTimeout(timer),reject(err)}),child.on("close",code=>{clearTimeout(timer);let out=Buffer.concat(chunks).toString("utf8"),errOut=Buffer.concat(errChunks).toString("utf8");if(code!==0){reject(new Error(errOut.trim()||`dmrun-lsp exited with code ${code}`));return}try{resolve2(JSON.parse(out))}catch(parseErr){reject(new Error(`Invalid JSON from dmrun-lsp: ${String(parseErr)}`))}}),child.stdin.write(JSON.stringify(stdinJson)),child.stdin.end()})}var AtelierBridge=class{deps;constructor(deps){this.deps=deps}requireBin(){let bin=this.deps.resolveLspBin();if(!bin)throw new Error("Could not locate 'dmrun-lsp' binary. Build with `cargo build --release -p dmrun-lsp` or set `dmrun.lspPath`.");return bin}async inspectDmi(filePath){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmi/inspect",{path:filePath},void 0,2e4)}catch{}return runCliJson(this.requireBin(),["--dmi-inspect",filePath])}async saveDmi(filePath,payload){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmi/save",{path:filePath,...payload},void 0,3e4)}catch{}return runCliJson(this.requireBin(),["--dmi-save",filePath],payload)}async createDmi(filePath,payload){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmi/create",{path:filePath,...payload},void 0,2e4)}catch{}return runCliJson(this.requireBin(),["--dmi-create",filePath],payload)}async listDmiFiles(query){let client=this.deps.getClient();if(client?.isRunning)try{let res=await client.customRequest("dmrun/dmi/list",{query,limit:5e3});if(Array.isArray(res))return res}catch{}return[]}async listDmmFiles(query){let client=this.deps.getClient();if(client?.isRunning)try{let res=await client.customRequest("dmrun/dmm/list",{query,limit:5e3});if(Array.isArray(res))return res}catch{}return[]}async dmmSummary(filePath,z=1){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmm/summary",{path:filePath,z},void 0,3e4)}catch{}return runCliJson(this.requireBin(),["--dmm-summary",filePath,String(z)])}async dmmTile(filePath,x,y,z=1){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmm/tile",{path:filePath,x,y,z},void 0,15e3)}catch{}return runCliJson(this.requireBin(),["--dmm-tile",filePath,String(x),String(y),String(z)])}async dmmSearch(filePath,query){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmm/search",{path:filePath,query,limit:300},void 0,2e4)}catch{}return runCliJson(this.requireBin(),["--dmm-search",filePath,query])}async dmmScene(filePath,z=1){let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmm/scene",{path:filePath,z},void 0,45e3)}catch{}return runCliJson(this.requireBin(),["--dmm-scene",filePath,String(z)],void 0,45e3)}async loadDmiBundles(assetRoot,paths){if(paths.length===0)return{bundles:[]};let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/dmi/bundles",{assetRoot,paths},void 0,3e4)}catch{}return runCliJson(this.requireBin(),["--dmi-bundles",assetRoot],{paths},3e4)}async resolveSprites(assetRoot,items){if(items.length===0)return{items:[]};let client=this.deps.getClient();if(client?.isRunning)try{return await client.customRequest("dmrun/sprite/resolve",{assetRoot,items},void 0,3e4)}catch{}return runCliJson(this.requireBin(),["--sprite-resolve",assetRoot],{items},3e4)}};function workspaceRelativeOrBase(filePath,roots){for(let root of roots){let rel=path.relative(root,filePath).split(path.sep).join("/");if(rel&&!rel.startsWith("..")&&!path.isAbsolute(rel))return rel}return path.basename(filePath)}var vscode2=__toESM(require("vscode")),crypto=__toESM(require("crypto")),fs=__toESM(require("fs")),path2=__toESM(require("path"));var vscode=__toESM(require("vscode"));var MESSAGES_ZH_TW={"status.title":"DMRun \u5DE5\u574A","status.tooltip":`\u9EDE\u64CA\u958B\u555F DMRun Studio ({studioUrl})
\u8A9E\u8A00\u670D\u52D9: {lspSummary}
\u71B1\u91CD\u8F09\u7AEF\u9EDE: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: \u627E\u4E0D\u5230 'dmrun-lsp'\u3002\u8ACB\u5148\u57F7\u884C `cargo build --release -p dmrun-lsp` \u6216\u5728\u8A2D\u5B9A\u4E2D\u6307\u5B9A `dmrun.lspPath`\u3002","lsp.notFoundShort":"\u627E\u4E0D\u5230 dmrun-lsp","lsp.started":"DMRun: \u8A9E\u8A00\u4F3A\u670D\u5668\u5DF2\u555F\u52D5 ({name} {version})\u3002","lsp.startFailed":"DMRun: \u555F\u52D5 dmrun-lsp \u5931\u6557: {error}","dap.notFound":"DMRun: \u627E\u4E0D\u5230 'dmrun-dap'\u3002\u8ACB\u5148\u57F7\u884C `cargo build --release -p dmrun-lsp` \u6216\u8A2D\u5B9A `dmrun.dapPath`\u3002","bin.notFound":"DMRun: \u627E\u4E0D\u5230 'dmrun' \u4E3B\u7A0B\u5F0F\u3002\u8ACB\u5148\u57F7\u884C `cargo build --release -p dmrun` \u6216\u8A2D\u5B9A `dmrun.binPath`\u3002","studio.notResponding":"DMRun Studio \u5728 {url} \u672A\u56DE\u61C9\u3002","studio.launchBtn":"\u5728\u7D42\u7AEF\u6A5F\u555F\u52D5 dmrun studio","studio.openAnywayBtn":"\u4ECD\u7136\u958B\u555F\u7DB2\u5740","studio.starting":"\u6B63\u5728\u7D42\u7AEF\u6A5F\u555F\u52D5 DMRun Studio\uFF0C\u5C31\u7DD2\u5F8C\u53EF\u9020\u8A2A {url}\u3002","reload.forbidden":"DMRun \u71B1\u91CD\u8F09\u88AB\u62D2\u7D55 (HTTP 403)\u3002\u8ACB\u6AA2\u67E5 `dmrun.adminToken` (DMRUN_ADMIN_TOKEN)\u3002","reload.unavailable":"DMRun \u71B1\u91CD\u8F09\u7121\u6CD5\u4F7F\u7528 (HTTP 404)\u3002\u8ACB\u78BA\u8A8D\u4F3A\u670D\u5668\u4EE5 `--hot-reload` \u555F\u52D5\u3002","reload.httpFailed":"DMRun \u71B1\u91CD\u8F09\u5931\u6557 (HTTP {status}): {body}","reload.failed":"DMRun \u71B1\u91CD\u8F09\u5931\u6557 ({ms}): {error}","reload.success":"DMRun \u71B1\u91CD\u8F09\u5B8C\u6210: {summary}\uFF0C\u8017\u6642 {ms}{suffix}","reload.rebootSuffix":"\uFF08{count} \u8655\u7D50\u69CB\u6027\u8B8A\u66F4\u9700\u8981\u91CD\u555F\u751F\u6548\uFF09","reload.unreachable":"DMRun \u71B1\u91CD\u8F09\u7121\u6CD5\u9023\u7DDA {endpoint}: {error}","reload.procs":"{count} \u500B proc","reload.assets":"{count} \u500B\u8CC7\u6E90","reload.skin":"\u4ECB\u9762\u76AE\u819A","run.noDme":"DMRun: \u76EE\u524D\u5DE5\u4F5C\u5340\u627E\u4E0D\u5230 .dme \u6A94\u6848\u3002","run.pickDme":"\u9078\u64C7\u8981\u4EE5\u71B1\u91CD\u8F09\u6A21\u5F0F\u555F\u52D5\u7684 .dme \u4E16\u754C (--lenient --hot-reload)","tree.globalProcs":"\u5168\u57DF\u7A0B\u5E8F (Global Procs)","tree.globalVars":"\u5168\u57DF\u8B8A\u6578 (Global Vars)","tree.macros":"\u5DE8\u96C6\u5B9A\u7FA9 (#define)","tree.dmiGroup":"DMI \u7CBE\u9748\u8868 (.dmi)","tree.dmmGroup":"DMM \u5730\u5716 (.dmm)","tree.builtinsMsg":"DM \u7269\u4EF6\u6A39: \u5DF2{state}\u5167\u5EFA\u985E\u578B\u8207\u6210\u54E1\u3002","tree.inheritedMsg":"DM \u7269\u4EF6\u6A39: \u5DF2{state}\u7E7C\u627F\u7684\u8B8A\u6578\u8207\u7A0B\u5E8F\u3002","tree.shown":"\u986F\u793A","tree.hidden":"\u96B1\u85CF","tree.filterTitle":"\u7BE9\u9078 DM \u7269\u4EF6\u6A39","tree.filterPrompt":"\u8F38\u5165\u985E\u578B\u8DEF\u5F91\u95DC\u9375\u5B57\uFF08\u7559\u7A7A\u6E05\u9664\u7BE9\u9078\uFF09","tree.notInType":"\u76EE\u524D\u6E38\u6A19\u4E0D\u5728 DM \u985E\u578B\u5B9A\u7FA9\u5340\u584A\u5167\u3002","tree.assetsFilterTitle":"\u7BE9\u9078\u5DE5\u4F5C\u5340\u8CC7\u6E90 (.dmi / .dmm)","tree.assetsFilterPrompt":"\u8F38\u5165\u6A94\u540D\u95DC\u9375\u5B57\uFF08\u7559\u7A7A\u6E05\u9664\u7BE9\u9078\uFF09","tree.gotoDef":"\u79FB\u81F3\u5B9A\u7FA9","tree.openDmiEditor":"\u5728 DMRun DMI \u7DE8\u8F2F\u5668\u4E2D\u958B\u555F","tree.previewDmm":"\u9810\u89BD DMM \u5730\u5716","dmi.createLabel":"\u5EFA\u7ACB DMI","dmi.pickDims":"\u9078\u64C7 DMI \u55AE\u683C\u5716\u793A\u5C3A\u5BF8","dmi.dim32Desc":"\u6A19\u6E96 SS13 \u5730\u683C / \u7269\u54C1\u5716\u793A","dmi.dim64Desc":"\u5927\u578B\u7CBE\u9748 / \u8F09\u5177 / Boss","dmi.dim16Desc":"\u8FF7\u4F60 HUD / \u5C0F\u5716\u793A","dmi.dim48Desc":"\u9AD8\u5927\u751F\u7269 / \u4E2D\u578B\u6A5F\u68B0","dmi.dimCustomLabel":"\u81EA\u8A02...","dmi.dimCustomDesc":"\u624B\u52D5\u8F38\u5165 \u5BEC\xD7\u9AD8","dmi.dimCustomTitle":"\u81EA\u8A02 DMI \u5C3A\u5BF8","dmi.dimCustomPrompt":"\u8ACB\u8F38\u5165 \u5BECx\u9AD8\uFF08\u4F8B\u5982 32x64\uFF09","dmi.dimInvalid":"\u5C3A\u5BF8\u683C\u5F0F\u7121\u6548\uFF0C\u8ACB\u4F7F\u7528 \u5BECx\u9AD8\uFF08\u4F8B\u5982 32x32\uFF09\u3002","dmi.stateTitle":"\u521D\u59CB icon_state \u540D\u7A31","dmi.statePrompt":"\u7559\u7A7A\u5247\u5EFA\u7ACB\u9810\u8A2D\u7A7A\u72C0\u614B","dmi.pickDirs":"\u9078\u64C7\u65B9\u5411\u6578\u91CF","dmi.dir1Desc":"\u55AE\u65B9\u5411\uFF08\u5357\uFF09","dmi.dir4Desc":"\u56DB\u65B9\u5411\uFF08\u5357\u3001\u5317\u3001\u6771\u3001\u897F\uFF09","dmi.dir8Desc":"\u516B\u65B9\u5411\uFF08\u542B\u659C\u5411\uFF09","dmi.createFailed":"\u5EFA\u7ACB DMI \u5931\u6557: {error}","dmi.copiedSnippet":'\u5DF2\u8907\u88FD "{target}" \u7684 DM \u5716\u793A\u7A0B\u5F0F\u78BC\u7247\u6BB5',"dmi.saveReloadFailed":"DMRun DMI \u5132\u5B58\u4E26\u71B1\u91CD\u8F09\u5931\u6557: {error}","dmi.importLabel":"\u532F\u5165\u5230\u76EE\u524D\u5F71\u683C","dmi.importFailed":"\u8B80\u53D6\u5716\u7247\u5931\u6557: {error}","dmi.exportLabel":"\u532F\u51FA PNG","dmi.exportedPng":"\u5DF2\u532F\u51FA PNG \u5230 {file}","dmi.exportFailed":"\u532F\u51FA PNG \u5931\u6557: {error}","dmm.panelTitle":"\u5730\u5716: {name}","dmm.openLabel":"\u9810\u89BD DMM \u5730\u5716","dmm.noDef":"DMRun: \u627E\u4E0D\u5230 {path} \u7684\u5B9A\u7FA9","web.dmi.loading":"\u6B63\u5728\u8F09\u5165 DMI...","web.dmi.copySnippet":"\u8907\u88FD DM \u7A0B\u5F0F\u78BC","web.dmi.copySnippetTip":"\u8907\u88FD icon \u8207 icon_state \u7A0B\u5F0F\u78BC\u7247\u6BB5","web.dmi.importPng":"\u532F\u5165 PNG","web.dmi.importPngTip":"\u532F\u5165 PNG \u5230\u76EE\u524D\u5F71\u683C","web.dmi.exportPng":"\u532F\u51FA PNG","web.dmi.exportPngTip":"\u5C07\u76EE\u524D\u5F71\u683C\u532F\u51FA\u70BA PNG","web.dmi.saveReload":"\u5132\u5B58\u4E26\u71B1\u91CD\u8F09","web.dmi.saveReloadTip":"\u5132\u5B58 DMI \u4E26\u7ACB\u5373\u71B1\u91CD\u8F09 DMRun \u4F3A\u670D\u5668","web.dmi.filterPlaceholder":"\u641C\u5C0B icon_state...","web.dmi.addState":"+ \u72C0\u614B","web.dmi.dupState":"\u8907\u88FD","web.dmi.delState":"\u522A\u9664","web.dmi.moveUp":"\u4E0A\u79FB\u72C0\u614B","web.dmi.moveDown":"\u4E0B\u79FB\u72C0\u614B","web.dmi.pencil":"\u756B\u7B46","web.dmi.eraser":"\u6A61\u76AE\u64E6","web.dmi.fill":"\u586B\u8272","web.dmi.dropper":"\u6EF4\u7BA1","web.dmi.line":"\u76F4\u7DDA","web.dmi.rect":"\u77E9\u5F62","web.dmi.undo":"\u5FA9\u539F","web.dmi.redo":"\u91CD\u505A","web.dmi.mirrorX":"\u5DE6\u53F3\u93E1\u50CF","web.dmi.mirrorY":"\u4E0A\u4E0B\u93E1\u50CF","web.dmi.grid":"\u683C\u7DDA","web.dmi.onion":"\u6D0B\u8525\u76AE","web.dmi.flipH":"\u6C34\u5E73\u7FFB\u8F49","web.dmi.flipV":"\u5782\u76F4\u7FFB\u8F49","web.dmi.rotCW":"\u9806\u8F4990\xB0","web.dmi.clear":"\u6E05\u7A7A","web.dmi.zoom":"\u7E2E\u653E","web.dmi.ready":"\u5C31\u7DD2\uFF08DMRun \u7D14 Rust \u7121\u640D DMI \u7DE8\u89E3\u78BC\uFF09","web.dmi.unsaved":"\u6709\u672A\u5132\u5B58\u8B8A\u66F4\uFF08\u6309 Ctrl+S \u5132\u5B58\uFF09","web.dmi.savingReload":"\u6B63\u5728\u5132\u5B58\u4E26\u71B1\u91CD\u8F09...","web.dmi.loaded":"\u5DF2\u8F09\u5165 ({bytes} B)","web.dmi.saved":"\u5DF2\u5132\u5B58 ({bytes} B\uFF0C\u5171 {count} \u500B\u72C0\u614B)","web.dmi.animPreview":"\u52D5\u756B\u9810\u89BD","web.dmi.pause":"\u66AB\u505C","web.dmi.play":"\u64AD\u653E","web.dmi.frameLabel":"\u7B2C {cur}/{total} \u683C","web.dmi.dirLabel":"\u65B9\u5411: {label} ({byond})","web.dmi.direction":"\u65B9\u5411","web.dmi.dir1":"1 \u65B9\u5411","web.dmi.dir4":"4 \u65B9\u5411","web.dmi.dir8":"8 \u65B9\u5411","web.dmi.stateProps":"\u72C0\u614B\u5C6C\u6027","web.dmi.name":"\u540D\u7A31","web.dmi.loop":"\u5FAA\u74B0","web.dmi.hotspot":"\u71B1\u9EDE","web.dmi.rewind":"\u5F80\u8FD4\u64AD\u653E","web.dmi.movement":"\u79FB\u52D5\u72C0\u614B","web.dmi.addFrame":"+ \u52A0\u683C","web.dmi.dupFrame":"\u8907\u88FD\u683C","web.dmi.delFrame":"\u522A\u683C","web.dmi.colorPalette":"\u984F\u8272\u8207\u8ABF\u8272\u76E4","web.dmi.sheetColors":"\u76EE\u524D\u5716\u96C6\u8272\u76E4","web.dmi.stateCount":"{count} \u500B\u72C0\u614B","web.dmi.sheetDims":"{w}\xD7{h}\uFF08\u5716\u96C6 {sw}\xD7{sh}\uFF09","web.dmi.defaultEmptyState":"\uFF08\u9810\u8A2D\u7A7A\u72C0\u614B\uFF09","web.dmi.delayTip":"\u5F71\u683C\u5EF6\u9072\uFF08\u55AE\u4F4D 0.1 \u79D2\uFF0C1 = 100ms\uFF09","web.dmi.dirS":"\u5357","web.dmi.dirN":"\u5317","web.dmi.dirE":"\u6771","web.dmi.dirW":"\u897F","web.dmi.dirSE":"\u6771\u5357","web.dmi.dirSW":"\u897F\u5357","web.dmi.dirNE":"\u6771\u5317","web.dmi.dirNW":"\u897F\u5317","web.dmm.loading":"\u6B63\u5728\u8F09\u5165\u5730\u5716\u8207\u5716\u793A...","web.dmm.openRaw":"\u958B\u555F\u539F\u59CB\u78BC .dmm","web.dmm.zoom":"\u7E2E\u653E","web.dmm.fit":"\u7B26\u5408\u8996\u7A97","web.dmm.reset1x":"100%","web.dmm.panMode":"\u6293\u624B\u5E73\u79FB","web.dmm.panHint":"\u6EFE\u8F2A\u7E2E\u653E \xB7 \u53F3\u9375/\u4E2D\u9375\u6216\u6309\u4F4F\u7A7A\u767D\u9375\u62D6\u66F3\u5E73\u79FB \xB7 \u5DE6\u9375\u9EDE\u64CA\u6AA2\u8996\u5730\u683C","web.dmm.layerArea":"\u5340\u57DF","web.dmm.layerTurf":"\u5730\u683C","web.dmm.layerObj":"\u7269\u9AD4","web.dmm.layerMob":"\u751F\u7269","web.dmm.layerHelper":"\u8F14\u52A9\u6A19\u8A18","web.dmm.layerGrid":"\u683C\u7DDA","web.dmm.minimap":"\u5C0F\u5730\u5716","web.dmm.spritesProgress":"\u5716\u96C6\u8F09\u5165: {loaded}/{total}","web.dmm.spritesReady":"\u5DF2\u8F09\u5165 {total} \u500B DMI","web.dmm.noDme":"\u672A\u7D22\u5F15 .dme\uFF08\u984F\u8272\u56DE\u9000\u6A21\u5F0F\uFF09","web.dmm.openDmi":"\u7DE8\u8F2F DMI","web.dmm.searchTitle":"\u5728\u5730\u5716\u4E2D\u641C\u5C0B\u9810\u8A2D","web.dmm.searchBtn":"\u641C\u5C0B","web.dmm.clearSearch":"\u6E05\u9664","web.dmm.legend":"\u5716\u4F8B","web.dmm.clickHint":"\u9EDE\u64CA\u5730\u5716\u4E0A\u7684\u4EFB\u610F\u5730\u683C\uFF0C\u5373\u53EF\u6AA2\u8996\u8A72\u683C\u7684\u5B8C\u6574\u7CBE\u9748\u5716\u793A\u3001\u9810\u8A2D\u5806\u758A\u8207\u8B8A\u6578\u8986\u84CB\u3002","web.dmm.counts":"{turfs} \u5730\u683C \xB7 {objs} \u7269\u54C1 \xB7 {mobs} \u751F\u7269","web.dmm.tileHeader":"\u5EA7\u6A19 ({x}, {y}, {z}) \xB7 \u9375={key}","web.dmm.gotoTip":"\u9EDE\u64CA\u8DF3\u8F49\u5230 DM \u539F\u59CB\u78BC\u5B9A\u7FA9","web.dmm.searchHeader":"\u641C\u5C0B '{query}': \u5171 {count} \u8655\u76F8\u7B26","web.dmm.errorPrefix":"\u932F\u8AA4: ","toolchain.downloadBtn":"\u81EA\u52D5\u4E0B\u8F09\u5DE5\u5177\u93C8","toolchain.selectBtn":"\u624B\u52D5\u9078\u64C7\u7A0B\u5F0F...","toolchain.downloading":"\u6B63\u5728\u4E0B\u8F09 DMRun \u5DE5\u5177\u93C8 ({platform})...","toolchain.downloaded":"DMRun \u5DE5\u5177\u93C8\u5DF2\u5B89\u88DD\u81F3 {dir}\uFF0C\u6B63\u5728\u91CD\u65B0\u555F\u52D5\u8A9E\u8A00\u4F3A\u670D\u5668...","toolchain.downloadFailed":"\u4E0B\u8F09 DMRun \u5DE5\u5177\u93C8\u5931\u6557: {error}","toolchain.unsupported":"\u76EE\u524D\u5E73\u53F0 ({platform}) \u66AB\u7121\u9810\u7DE8\u8B6F DMRun \u5DE5\u5177\u93C8\u3002\u8ACB\u57F7\u884C `cargo build --release -p dmrun-lsp` \u7DE8\u8B6F\u6216\u8A2D\u5B9A `dmrun.lspPath`\u3002","dme.selectPlaceholder":"\u9078\u64C7\u76EE\u524D\u5DE5\u4F5C\u5340\u4F7F\u7528\u7684\u4E3B .dme \u5C08\u6848\uFF08LSP / \u555F\u52D5 / \u5075\u932F\u5171\u7528\uFF09","panel.noDme":"\u672A\u5075\u6E2C\u5230 .dme","panel.none":"\u7121","panel.autoTag":"\u81EA\u52D5","panel.lspRunning":"\u57F7\u884C\u4E2D","panel.lspStarting":"\u555F\u52D5\u4E2D...","panel.lspStopped":"\u5DF2\u505C\u6B62","panel.lspMissing":"\u672A\u5B89\u88DD","panel.secActions":"\u4E00\u9375\u64CD\u4F5C","panel.actRunWorld":"\u4E00\u9375\u555F\u52D5\u4E16\u754C (\u71B1\u91CD\u8F09)","panel.actRunWorldTip":"\u4EE5 --lenient --hot-reload \u8207\u76EE\u524D\u5DE8\u96C6\u5B9A\u7FA9\u555F\u52D5 DMRun \u4F3A\u670D\u5668\uFF0C\u5C31\u7DD2\u5F8C\u81EA\u52D5\u5728\u700F\u89BD\u5668\u958B\u555F Web \u7AEF","panel.actOpenWebClient":"\u958B\u555F Web \u7528\u6236\u7AEF","panel.actOpenWebClientTip":"\u5728\u700F\u89BD\u5668\u4E2D\u958B\u555F\u76EE\u524D\u57F7\u884C\u7684\u4E16\u754C\uFF08\u9810\u8A2D\u5916\u90E8\u700F\u89BD\u5668\u4EE5\u5B8C\u6574\u652F\u63F4 WebGPU/WebGL2\uFF09","panel.browserExternal":"\u5916\u90E8\u700F\u89BD\u5668","panel.browserBuiltin":"\u5167\u5EFA\u700F\u89BD\u5668","panel.actDebugWorld":"\u5075\u932F\u4E16\u754C (F5)","panel.actDebugWorldTip":"\u555F\u52D5 DMRun DAP \u4E2D\u65B7\u9EDE\u5075\u932F\u5DE5\u4F5C\u968E\u6BB5","panel.actHotReload":"\u89F8\u767C\u4F3A\u670D\u5668\u71B1\u91CD\u8F09","panel.actOpenStudio":"\u958B\u555F DMRun Studio","panel.actPreviewDmm":"\u9810\u89BD DMM \u5730\u5716","panel.actPreviewDmmTip":"\u958B\u555F\u5B8C\u6574\u5716\u793A\u4E92\u52D5\u5F0F DMM \u5730\u5716\u6AA2\u8996\u5668","panel.actCreateDmi":"\u65B0\u5EFA DMI \u7CBE\u9748\u5716\u96C6","panel.actCreateDmiTip":"\u5EFA\u7ACB\u65B0\u7684 .dmi \u6A94\u6848\u4E26\u958B\u555F\u5167\u5EFA\u50CF\u7D20\u7DE8\u8F2F\u5668","panel.secEnv":"\u5C08\u6848\u8207\u5DE5\u5177\u93C8","panel.envDme":"\u76EE\u524D .dme","panel.envDefines":"\u7DE8\u8B6F\u5DE8\u96C6 (-D)","panel.envDefinesTip":"\u524D\u7F6E\u8655\u7406\u5DE8\u96C6\uFF08SS13/TG \u7A0B\u5F0F\u78BC\u5EAB\u9810\u8A2D\u81EA\u52D5\u52A0\u5165 -D CBT\uFF09\u3002\u9EDE\u64CA\u958B\u555F\u8A2D\u5B9A\u3002","panel.envLsp":"\u8A9E\u8A00\u4F3A\u670D\u5668","panel.envLspRestartTip":"\u9EDE\u64CA\u91CD\u65B0\u555F\u52D5 dmrun-lsp","panel.envLspDownloadTip":"\u9EDE\u64CA\u4E0B\u8F09\u9810\u7DE8\u8B6F DMRun \u5DE5\u5177\u93C8","panel.actRestartLsp":"\u91CD\u65B0\u555F\u52D5\u8A9E\u8A00\u4F3A\u670D\u5668","panel.actDownloadToolchain":"\u4E0B\u8F09 / \u66F4\u65B0\u5DE5\u5177\u93C8","panel.actSettings":"\u958B\u555F DMRun \u8A2D\u5B9A","panel.envWorldPort":"\u4E16\u754C\u9023\u63A5\u57E0","panel.envStudioPort":"Studio \u9023\u63A5\u57E0","panel.envPortTip":"\u9EDE\u64CA\u81EA\u7531\u4FEE\u6539\u9023\u63A5\u57E0\uFF08\u5982 8888\uFF09\u6216\u5B8C\u6574\u7DB2\u5740","panel.envRuntime":"\u5F15\u64CE\u57F7\u884C\u6642\u671F (dmrun)","panel.runtimeReady":"\u5DF2\u5C31\u7DD2","panel.envRuntimeReadyTip":"\u5DF2\u627E\u5230 dmrun \u4F3A\u670D\u5668\u7A0B\u5F0F\uFF0C\u9EDE\u64CA\u53EF\u8ABF\u6574\u8DEF\u5F91","panel.envRuntimeDownloadTip":"\u9EDE\u64CA\u81EA\u52D5\u4E0B\u8F09\u9810\u7DE8\u8B6F DMRun \u4F3A\u670D\u5668\u57F7\u884C\u6642\u671F\uFF08\u7121\u9700\u672C\u6A5F\u5009\u5EAB\uFF09","panel.actDownloadRuntime":"\u4E0B\u8F09 / \u66F4\u65B0\u5F15\u64CE\u57F7\u884C\u6642\u671F (dmrun)","port.worldTitle":"\u8A2D\u5B9A DMRun \u4E16\u754C\u4F3A\u670D\u5668\u9023\u63A5\u57E0 / \u7DB2\u5740","port.studioTitle":"\u8A2D\u5B9A DMRun Studio \u9023\u63A5\u57E0 / \u7DB2\u5740","port.prompt":"\u8F38\u5165\u65B0\u9023\u63A5\u57E0\uFF08\u5982 8888\uFF09\u6216\u5B8C\u6574 URL\uFF08\u76EE\u524D\uFF1A{current}\uFF09","port.invalid":"\u9023\u63A5\u57E0\u6216\u7DB2\u5740\u683C\u5F0F\u7121\u6548\uFF0C\u8ACB\u8F38\u5165 1\u201365535 \u6216 http(s):// \u7DB2\u5740\u3002","port.updated":"DMRun \u670D\u52D9\u7DB2\u5740\u5DF2\u66F4\u65B0\u70BA {url}\u3002","runtime.downloadBtn":"\u81EA\u52D5\u4E0B\u8F09 DMRun \u57F7\u884C\u6642\u671F","runtime.downloading":"\u6B63\u5728\u4E0B\u8F09 DMRun \u5F15\u64CE\u57F7\u884C\u6642\u671F ({platform})...","runtime.downloaded":"DMRun \u5F15\u64CE\u57F7\u884C\u6642\u671F\u5DF2\u5B89\u88DD\u81F3 {file}\u3002","runtime.downloadFailed":"\u4E0B\u8F09 DMRun \u57F7\u884C\u6642\u671F\u5931\u6557: {error}","runtime.unsupported":"\u76EE\u524D\u5E73\u53F0 ({platform}) \u66AB\u7121\u9810\u7DE8\u8B6F DMRun \u57F7\u884C\u6642\u671F\uFF0C\u8ACB\u8A2D\u5B9A `dmrun.binPath`\u3002","webClient.waiting":"\u6B63\u5728\u555F\u52D5 {label}\uFF0C\u5C31\u7DD2\u5F8C\u5C07\u81EA\u52D5\u958B\u555F {url}...","webClient.notResponding":"DMRun \u4E16\u754C\u4F3A\u670D\u5668\u5728 {url} \u5C1A\u672A\u56DE\u61C9\u3002","webClient.launchBtn":"\u7ACB\u5373\u555F\u52D5\u4E16\u754C","webClient.openAnywayBtn":"\u4ECD\u7136\u958B\u555F"},MESSAGES_JA={"status.title":"DMRun Studio","status.tooltip":`\u30AF\u30EA\u30C3\u30AF\u3057\u3066 DMRun Studio \u3092\u958B\u304F ({studioUrl})
LSP: {lspSummary}
\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: 'dmrun-lsp' \u304C\u898B\u3064\u304B\u308A\u307E\u305B\u3093\u3002`cargo build --release -p dmrun-lsp` \u3067\u30D3\u30EB\u30C9\u3059\u308B\u304B `dmrun.lspPath` \u3092\u8A2D\u5B9A\u3057\u3066\u304F\u3060\u3055\u3044\u3002","lsp.notFoundShort":"dmrun-lsp \u672A\u691C\u51FA","lsp.started":"DMRun: \u8A00\u8A9E\u30B5\u30FC\u30D0\u30FC\u3092\u8D77\u52D5\u3057\u307E\u3057\u305F ({name} {version})\u3002","lsp.startFailed":"DMRun: dmrun-lsp \u306E\u8D77\u52D5\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","dap.notFound":"DMRun: 'dmrun-dap' \u304C\u898B\u3064\u304B\u308A\u307E\u305B\u3093\u3002`cargo build --release -p dmrun-lsp` \u3067\u30D3\u30EB\u30C9\u3059\u308B\u304B `dmrun.dapPath` \u3092\u8A2D\u5B9A\u3057\u3066\u304F\u3060\u3055\u3044\u3002","bin.notFound":"DMRun: 'dmrun' \u5B9F\u884C\u30D5\u30A1\u30A4\u30EB\u304C\u898B\u3064\u304B\u308A\u307E\u305B\u3093\u3002`cargo build --release -p dmrun` \u3067\u30D3\u30EB\u30C9\u3059\u308B\u304B `dmrun.binPath` \u3092\u8A2D\u5B9A\u3057\u3066\u304F\u3060\u3055\u3044\u3002","studio.notResponding":"DMRun Studio ({url}) \u304B\u3089\u5FDC\u7B54\u304C\u3042\u308A\u307E\u305B\u3093\u3002","studio.launchBtn":"\u30BF\u30FC\u30DF\u30CA\u30EB\u3067 dmrun studio \u3092\u8D77\u52D5","studio.openAnywayBtn":"\u305D\u306E\u307E\u307E URL \u3092\u958B\u304F","studio.starting":"\u30BF\u30FC\u30DF\u30CA\u30EB\u3067 DMRun Studio \u3092\u8D77\u52D5\u4E2D \u2014 \u6E96\u5099\u3067\u304D\u305F\u3089 {url} \u3092\u958B\u3044\u3066\u304F\u3060\u3055\u3044\u3002","reload.forbidden":"DMRun \u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u304C\u62D2\u5426\u3055\u308C\u307E\u3057\u305F (HTTP 403)\u3002`dmrun.adminToken` (DMRUN_ADMIN_TOKEN) \u3092\u78BA\u8A8D\u3057\u3066\u304F\u3060\u3055\u3044\u3002","reload.unavailable":"DMRun \u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u304C\u5229\u7528\u3067\u304D\u307E\u305B\u3093 (HTTP 404)\u3002\u30B5\u30FC\u30D0\u30FC\u3092 `--hot-reload` \u4ED8\u304D\u3067\u8D77\u52D5\u3057\u3066\u304F\u3060\u3055\u3044\u3002","reload.httpFailed":"DMRun \u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u5931\u6557 (HTTP {status}): {body}","reload.failed":"DMRun \u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u5931\u6557 ({ms}): {error}","reload.success":"DMRun \u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u5B8C\u4E86: {summary} ({ms}){suffix}","reload.rebootSuffix":"\uFF08{count} \u4EF6\u306E\u69CB\u9020\u5909\u66F4\u306F\u518D\u8D77\u52D5\u304C\u5FC5\u8981\uFF09","reload.unreachable":"DMRun \u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u5148 {endpoint} \u306B\u63A5\u7D9A\u3067\u304D\u307E\u305B\u3093: {error}","reload.procs":"{count} \u500B\u306E proc","reload.assets":"{count} \u500B\u306E\u30A2\u30BB\u30C3\u30C8","reload.skin":"\u30B9\u30AD\u30F3","run.noDme":"DMRun: \u73FE\u5728\u306E\u30EF\u30FC\u30AF\u30B9\u30DA\u30FC\u30B9\u306B .dme \u30D5\u30A1\u30A4\u30EB\u304C\u898B\u3064\u304B\u308A\u307E\u305B\u3093\u3002","run.pickDme":"\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u4ED8\u304D\u3067\u8D77\u52D5\u3059\u308B .dme \u30EF\u30FC\u30EB\u30C9\u3092\u9078\u629E (--lenient --hot-reload)","tree.globalProcs":"\u30B0\u30ED\u30FC\u30D0\u30EB proc","tree.globalVars":"\u30B0\u30ED\u30FC\u30D0\u30EB\u5909\u6570","tree.macros":"\u30DE\u30AF\u30ED (#define)","tree.dmiGroup":"DMI \u30B9\u30D7\u30E9\u30A4\u30C8\u30B7\u30FC\u30C8 (.dmi)","tree.dmmGroup":"DMM \u30DE\u30C3\u30D7 (.dmm)","tree.builtinsMsg":"DM \u30AA\u30D6\u30B8\u30A7\u30AF\u30C8\u30C4\u30EA\u30FC: \u7D44\u307F\u8FBC\u307F\u578B\u30FB\u30E1\u30F3\u30D0\u30FC\u3092{state}\u306B\u3057\u307E\u3057\u305F\u3002","tree.inheritedMsg":"DM \u30AA\u30D6\u30B8\u30A7\u30AF\u30C8\u30C4\u30EA\u30FC: \u7D99\u627F\u30E1\u30F3\u30D0\u30FC\u3092{state}\u306B\u3057\u307E\u3057\u305F\u3002","tree.shown":"\u8868\u793A","tree.hidden":"\u975E\u8868\u793A","tree.filterTitle":"DM \u30AA\u30D6\u30B8\u30A7\u30AF\u30C8\u30C4\u30EA\u30FC\u3092\u7D5E\u308A\u8FBC\u307F","tree.filterPrompt":"\u578B\u30D1\u30B9\u306E\u90E8\u5206\u6587\u5B57\u5217\u3092\u5165\u529B\uFF08\u7A7A\u3067\u30AF\u30EA\u30A2\uFF09","tree.notInType":"\u30AB\u30FC\u30BD\u30EB\u306F DM \u578B\u5B9A\u7FA9\u5185\u306B\u3042\u308A\u307E\u305B\u3093\u3002","tree.assetsFilterTitle":"\u30EF\u30FC\u30AF\u30B9\u30DA\u30FC\u30B9\u30A2\u30BB\u30C3\u30C8\u3092\u7D5E\u308A\u8FBC\u307F (.dmi / .dmm)","tree.assetsFilterPrompt":"\u30D5\u30A1\u30A4\u30EB\u540D\u306E\u90E8\u5206\u6587\u5B57\u5217\u3092\u5165\u529B\uFF08\u7A7A\u3067\u30AF\u30EA\u30A2\uFF09","tree.gotoDef":"\u5B9A\u7FA9\u3078\u79FB\u52D5","tree.openDmiEditor":"DMRun DMI \u30A8\u30C7\u30A3\u30BF\u30FC\u3067\u958B\u304F","tree.previewDmm":"DMM \u30DE\u30C3\u30D7\u3092\u30D7\u30EC\u30D3\u30E5\u30FC","dmi.createLabel":"DMI \u3092\u4F5C\u6210","dmi.pickDims":"DMI \u306E\u30BB\u30EB\u30B5\u30A4\u30BA\u3092\u9078\u629E","dmi.dim32Desc":"\u6A19\u6E96 SS13 \u30BF\u30A4\u30EB\uFF0F\u30A2\u30A4\u30C6\u30E0\u30A2\u30A4\u30B3\u30F3","dmi.dim64Desc":"\u5927\u578B\u30B9\u30D7\u30E9\u30A4\u30C8\uFF0F\u4E57\u308A\u7269\uFF0F\u30DC\u30B9","dmi.dim16Desc":"\u5C0F\u578B HUD\uFF0F\u30DF\u30CB\u30A2\u30A4\u30B3\u30F3","dmi.dim48Desc":"\u80CC\u306E\u9AD8\u3044\u30E2\u30D6\uFF0F\u4E2D\u578B\u6A5F\u68B0","dmi.dimCustomLabel":"\u30AB\u30B9\u30BF\u30E0...","dmi.dimCustomDesc":"\u4EFB\u610F\u306E \u5E45\xD7\u9AD8\u3055 \u3092\u5165\u529B","dmi.dimCustomTitle":"\u30AB\u30B9\u30BF\u30E0 DMI \u30B5\u30A4\u30BA","dmi.dimCustomPrompt":"\u5E45x\u9AD8\u3055 \u3092\u5165\u529B\uFF08\u4F8B: 32x64\uFF09","dmi.dimInvalid":"\u30B5\u30A4\u30BA\u5F62\u5F0F\u304C\u7121\u52B9\u3067\u3059\u3002\u5E45x\u9AD8\u3055\uFF08\u4F8B: 32x32\uFF09\u3067\u5165\u529B\u3057\u3066\u304F\u3060\u3055\u3044\u3002","dmi.stateTitle":"\u521D\u671F icon_state \u540D","dmi.statePrompt":"\u7A7A\u306E\u307E\u307E\u306B\u3059\u308B\u3068\u65E2\u5B9A\u306E\u7A7A\u30B9\u30C6\u30FC\u30C8\u3092\u4F5C\u6210","dmi.pickDirs":"\u65B9\u5411\u6570\u3092\u9078\u629E","dmi.dir1Desc":"1 \u65B9\u5411\uFF08\u5357\uFF09","dmi.dir4Desc":"4 \u65B9\u5411\uFF08\u5357\u30FB\u5317\u30FB\u6771\u30FB\u897F\uFF09","dmi.dir8Desc":"8 \u65B9\u5411\uFF08\u659C\u3081\u542B\u3080\uFF09","dmi.createFailed":"DMI \u306E\u4F5C\u6210\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","dmi.copiedSnippet":'"{target}" \u306E DM \u30A2\u30A4\u30B3\u30F3\u30B9\u30CB\u30DA\u30C3\u30C8\u3092\u30B3\u30D4\u30FC\u3057\u307E\u3057\u305F',"dmi.saveReloadFailed":"DMI \u4FDD\u5B58\uFF06\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","dmi.importLabel":"\u73FE\u5728\u306E\u30D5\u30EC\u30FC\u30E0\u306B\u30A4\u30F3\u30DD\u30FC\u30C8","dmi.importFailed":"\u753B\u50CF\u306E\u8AAD\u307F\u8FBC\u307F\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","dmi.exportLabel":"PNG \u3092\u30A8\u30AF\u30B9\u30DD\u30FC\u30C8","dmi.exportedPng":"{file} \u3078 PNG \u3092\u30A8\u30AF\u30B9\u30DD\u30FC\u30C8\u3057\u307E\u3057\u305F","dmi.exportFailed":"PNG \u306E\u30A8\u30AF\u30B9\u30DD\u30FC\u30C8\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","dmm.panelTitle":"\u30DE\u30C3\u30D7: {name}","dmm.openLabel":"DMM \u30DE\u30C3\u30D7\u3092\u30D7\u30EC\u30D3\u30E5\u30FC","dmm.noDef":"DMRun: {path} \u306E\u5B9A\u7FA9\u304C\u898B\u3064\u304B\u308A\u307E\u305B\u3093","web.dmi.loading":"DMI \u3092\u8AAD\u307F\u8FBC\u307F\u4E2D...","web.dmi.copySnippet":"DM \u30B3\u30FC\u30C9\u3092\u30B3\u30D4\u30FC","web.dmi.copySnippetTip":"icon \u3068 icon_state \u306E DM \u30B9\u30CB\u30DA\u30C3\u30C8\u3092\u30B3\u30D4\u30FC","web.dmi.importPng":"PNG \u30A4\u30F3\u30DD\u30FC\u30C8","web.dmi.importPngTip":"\u73FE\u5728\u306E\u30D5\u30EC\u30FC\u30E0\u3078 PNG \u3092\u8AAD\u307F\u8FBC\u307F","web.dmi.exportPng":"PNG \u30A8\u30AF\u30B9\u30DD\u30FC\u30C8","web.dmi.exportPngTip":"\u73FE\u5728\u306E\u30D5\u30EC\u30FC\u30E0\u3092 PNG \u3068\u3057\u3066\u4FDD\u5B58","web.dmi.saveReload":"\u4FDD\u5B58\uFF06\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9","web.dmi.saveReloadTip":"DMI \u3092\u4FDD\u5B58\u3057\u3066 DMRun \u30B5\u30FC\u30D0\u30FC\u3092\u5373\u5EA7\u306B\u30EA\u30ED\u30FC\u30C9","web.dmi.filterPlaceholder":"icon_state \u3092\u691C\u7D22...","web.dmi.addState":"+ \u30B9\u30C6\u30FC\u30C8","web.dmi.dupState":"\u8907\u88FD","web.dmi.delState":"\u524A\u9664","web.dmi.moveUp":"\u4E0A\u3078\u79FB\u52D5","web.dmi.moveDown":"\u4E0B\u3078\u79FB\u52D5","web.dmi.pencil":"\u925B\u7B46","web.dmi.eraser":"\u6D88\u3057\u30B4\u30E0","web.dmi.fill":"\u5857\u308A\u3064\u3076\u3057","web.dmi.dropper":"\u30B9\u30DD\u30A4\u30C8","web.dmi.line":"\u76F4\u7DDA","web.dmi.rect":"\u77E9\u5F62","web.dmi.undo":"\u5143\u306B\u623B\u3059","web.dmi.redo":"\u3084\u308A\u76F4\u3059","web.dmi.mirrorX":"\u5DE6\u53F3\u5BFE\u79F0","web.dmi.mirrorY":"\u4E0A\u4E0B\u5BFE\u79F0","web.dmi.grid":"\u30B0\u30EA\u30C3\u30C9","web.dmi.onion":"\u30AA\u30CB\u30AA\u30F3","web.dmi.flipH":"\u6C34\u5E73\u53CD\u8EE2","web.dmi.flipV":"\u5782\u76F4\u53CD\u8EE2","web.dmi.rotCW":"90\xB0\u56DE\u8EE2","web.dmi.clear":"\u6D88\u53BB","web.dmi.zoom":"\u30BA\u30FC\u30E0","web.dmi.ready":"\u6E96\u5099\u5B8C\u4E86\uFF08DMRun \u7D14 Rust \u30ED\u30B9\u30EC\u30B9 DMI \u30B3\u30FC\u30C7\u30C3\u30AF\uFF09","web.dmi.unsaved":"\u672A\u4FDD\u5B58\u306E\u5909\u66F4\u304C\u3042\u308A\u307E\u3059\uFF08Ctrl+S \u3067\u4FDD\u5B58\uFF09","web.dmi.savingReload":"\u4FDD\u5B58\uFF06\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9\u4E2D...","web.dmi.loaded":"\u8AAD\u307F\u8FBC\u307F\u5B8C\u4E86 ({bytes} B)","web.dmi.saved":"\u4FDD\u5B58\u3057\u307E\u3057\u305F ({bytes} B\u3001{count} \u30B9\u30C6\u30FC\u30C8)","web.dmi.animPreview":"\u30A2\u30CB\u30E1\u30D7\u30EC\u30D3\u30E5\u30FC","web.dmi.pause":"\u4E00\u6642\u505C\u6B62","web.dmi.play":"\u518D\u751F","web.dmi.frameLabel":"\u30D5\u30EC\u30FC\u30E0 {cur}/{total}","web.dmi.dirLabel":"\u65B9\u5411: {label} ({byond})","web.dmi.direction":"\u65B9\u5411","web.dmi.dir1":"1 \u65B9\u5411","web.dmi.dir4":"4 \u65B9\u5411","web.dmi.dir8":"8 \u65B9\u5411","web.dmi.stateProps":"\u30B9\u30C6\u30FC\u30C8\u5C5E\u6027","web.dmi.name":"\u540D\u524D","web.dmi.loop":"\u30EB\u30FC\u30D7","web.dmi.hotspot":"\u30DB\u30C3\u30C8\u30B9\u30DD\u30C3\u30C8","web.dmi.rewind":"\u5F80\u5FA9\u518D\u751F","web.dmi.movement":"\u79FB\u52D5\u30B9\u30C6\u30FC\u30C8","web.dmi.addFrame":"+ \u30D5\u30EC\u30FC\u30E0","web.dmi.dupFrame":"\u8907\u88FD","web.dmi.delFrame":"\u524A\u9664","web.dmi.colorPalette":"\u30AB\u30E9\u30FC\uFF06\u30D1\u30EC\u30C3\u30C8","web.dmi.sheetColors":"\u30B7\u30FC\u30C8\u4F7F\u7528\u8272","web.dmi.stateCount":"{count} \u30B9\u30C6\u30FC\u30C8","web.dmi.sheetDims":"{w}\xD7{h} (\u30B7\u30FC\u30C8 {sw}\xD7{sh})","web.dmi.defaultEmptyState":"\uFF08\u65E2\u5B9A\u306E\u7A7A\u30B9\u30C6\u30FC\u30C8\uFF09","web.dmi.delayTip":"\u30D5\u30EC\u30FC\u30E0\u9045\u5EF6\uFF080.1 \u79D2\u5358\u4F4D\u30011 = 100ms\uFF09","web.dmi.dirS":"\u5357","web.dmi.dirN":"\u5317","web.dmi.dirE":"\u6771","web.dmi.dirW":"\u897F","web.dmi.dirSE":"\u5357\u6771","web.dmi.dirSW":"\u5357\u897F","web.dmi.dirNE":"\u5317\u6771","web.dmi.dirNW":"\u5317\u897F","web.dmm.loading":"\u30DE\u30C3\u30D7\u3068\u30B9\u30D7\u30E9\u30A4\u30C8\u3092\u8AAD\u307F\u8FBC\u307F\u4E2D...","web.dmm.openRaw":"\u30BD\u30FC\u30B9 .dmm \u3092\u958B\u304F","web.dmm.zoom":"\u30BA\u30FC\u30E0","web.dmm.fit":"\u5168\u4F53\u8868\u793A","web.dmm.reset1x":"100%","web.dmm.panMode":"\u30D1\u30F3","web.dmm.panHint":"\u30DB\u30A4\u30FC\u30EB: \u30BA\u30FC\u30E0 \xB7 \u53F3/\u4E2D\u30C9\u30E9\u30C3\u30B0\u307E\u305F\u306F Space+\u30C9\u30E9\u30C3\u30B0: \u79FB\u52D5 \xB7 \u30AF\u30EA\u30C3\u30AF: \u30BF\u30A4\u30EB\u691C\u67FB","web.dmm.layerArea":"\u30A8\u30EA\u30A2","web.dmm.layerTurf":"\u5E8A\u30FB\u58C1","web.dmm.layerObj":"\u30AA\u30D6\u30B8\u30A7\u30AF\u30C8","web.dmm.layerMob":"\u30E2\u30D6","web.dmm.layerHelper":"\u30D8\u30EB\u30D1\u30FC","web.dmm.layerGrid":"\u30B0\u30EA\u30C3\u30C9","web.dmm.minimap":"\u30DF\u30CB\u30DE\u30C3\u30D7","web.dmm.spritesProgress":"\u30B9\u30D7\u30E9\u30A4\u30C8: {loaded}/{total}","web.dmm.spritesReady":"{total} \u500B\u306E DMI \u8AAD\u8FBC\u6E08","web.dmm.noDme":".dme \u672A\u30A4\u30F3\u30C7\u30C3\u30AF\u30B9\uFF08\u7C21\u6613\u30AB\u30E9\u30FC\u8868\u793A\uFF09","web.dmm.openDmi":"DMI \u7DE8\u96C6","web.dmm.searchTitle":"\u30DE\u30C3\u30D7\u5185\u30D7\u30EC\u30CF\u30D6\u691C\u7D22","web.dmm.searchBtn":"\u691C\u7D22","web.dmm.clearSearch":"\u30AF\u30EA\u30A2","web.dmm.legend":"\u51E1\u4F8B","web.dmm.clickHint":"\u30DE\u30C3\u30D7\u4E0A\u306E\u30BF\u30A4\u30EB\u3092\u30AF\u30EA\u30C3\u30AF\u3059\u308B\u3068\u3001\u30B9\u30D7\u30E9\u30A4\u30C8\u30FB\u30D7\u30EC\u30CF\u30D6\u4E00\u89A7\u30FB\u5909\u6570\u4E0A\u66F8\u304D\u3092\u78BA\u8A8D\u3067\u304D\u307E\u3059\u3002","web.dmm.counts":"turf {turfs} \xB7 obj {objs} \xB7 mob {mobs}","web.dmm.tileHeader":"\u30BF\u30A4\u30EB ({x}, {y}, {z}) \xB7 key={key}","web.dmm.gotoTip":"\u30AF\u30EA\u30C3\u30AF\u3057\u3066 DM \u5B9A\u7FA9\u3078\u79FB\u52D5","web.dmm.searchHeader":"\u691C\u7D22 '{query}': {count} \u4EF6\u4E00\u81F4","web.dmm.errorPrefix":"\u30A8\u30E9\u30FC: ","toolchain.downloadBtn":"\u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9","toolchain.selectBtn":"\u30D0\u30A4\u30CA\u30EA\u3092\u6307\u5B9A...","toolchain.downloading":"DMRun \u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9\u4E2D ({platform})...","toolchain.downloaded":"DMRun \u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u3092 {dir} \u306B\u30A4\u30F3\u30B9\u30C8\u30FC\u30EB\u3057\u307E\u3057\u305F\u3002\u8A00\u8A9E\u30B5\u30FC\u30D0\u30FC\u3092\u518D\u8D77\u52D5\u3057\u307E\u3059...","toolchain.downloadFailed":"DMRun \u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u306E\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","toolchain.unsupported":"{platform} \u5411\u3051\u306E\u30D3\u30EB\u30C9\u6E08\u307F DMRun \u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u306F\u3042\u308A\u307E\u305B\u3093\u3002`cargo build --release -p dmrun-lsp` \u3067\u30D3\u30EB\u30C9\u3059\u308B\u304B `dmrun.lspPath` \u3092\u8A2D\u5B9A\u3057\u3066\u304F\u3060\u3055\u3044\u3002","dme.selectPlaceholder":"DMRun LSP\u30FB\u8D77\u52D5\u30FB\u30C7\u30D0\u30C3\u30B0\u306B\u4F7F\u7528\u3059\u308B .dme \u30D7\u30ED\u30B8\u30A7\u30AF\u30C8\u3092\u9078\u629E","panel.noDme":".dme \u672A\u691C\u51FA","panel.none":"\u306A\u3057","panel.autoTag":"\u81EA\u52D5","panel.lspRunning":"\u7A3C\u50CD\u4E2D","panel.lspStarting":"\u8D77\u52D5\u4E2D...","panel.lspStopped":"\u505C\u6B62\u4E2D","panel.lspMissing":"\u672A\u30A4\u30F3\u30B9\u30C8\u30FC\u30EB","panel.secActions":"\u30AF\u30A4\u30C3\u30AF\u30A2\u30AF\u30B7\u30E7\u30F3","panel.actRunWorld":"\u30EF\u30FC\u30EB\u30C9\u3092\u8D77\u52D5 (\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9)","panel.actRunWorldTip":"--lenient --hot-reload \u3068\u73FE\u5728\u306E\u5B9A\u7FA9\u3067\u8D77\u52D5\u3057\u3001\u6E96\u5099\u5B8C\u4E86\u5F8C\u306B\u30D6\u30E9\u30A6\u30B6\u30FC\u3067 Web \u7AEF\u3092\u958B\u304D\u307E\u3059","panel.actOpenWebClient":"Web \u30AF\u30E9\u30A4\u30A2\u30F3\u30C8\u3092\u958B\u304F","panel.actOpenWebClientTip":"\u5B9F\u884C\u4E2D\u306E\u30EF\u30FC\u30EB\u30C9\u3092\u30D6\u30E9\u30A6\u30B6\u30FC\u3067\u958B\u304D\u307E\u3059\uFF08WebGPU \u5BFE\u5FDC\u306E\u5916\u90E8\u30D6\u30E9\u30A6\u30B6\u30FC\u63A8\u5968\uFF09","panel.browserExternal":"\u5916\u90E8\u30D6\u30E9\u30A6\u30B6\u30FC","panel.browserBuiltin":"VS Code","panel.actDebugWorld":"\u30EF\u30FC\u30EB\u30C9\u3092\u30C7\u30D0\u30C3\u30B0 (F5)","panel.actDebugWorldTip":"\u30D6\u30EC\u30FC\u30AF\u30DD\u30A4\u30F3\u30C8\u4ED8\u304D\u3067 DMRun DAP \u30C7\u30D0\u30C3\u30AC\u30FC\u3092\u8D77\u52D5","panel.actHotReload":"\u30B5\u30FC\u30D0\u30FC\u3092\u30DB\u30C3\u30C8\u30EA\u30ED\u30FC\u30C9","panel.actOpenStudio":"DMRun Studio \u3092\u958B\u304F","panel.actPreviewDmm":"DMM \u30DE\u30C3\u30D7\u3092\u30D7\u30EC\u30D3\u30E5\u30FC","panel.actPreviewDmmTip":"\u30D5\u30EB\u30A2\u30A4\u30B3\u30F3\u5BFE\u5FDC DMM \u30DE\u30C3\u30D7\u30D3\u30E5\u30FC\u30A2\u30FC\u3092\u958B\u304F","panel.actCreateDmi":"\u65B0\u898F DMI \u30B9\u30D7\u30E9\u30A4\u30C8\u4F5C\u6210","panel.actCreateDmiTip":"\u65B0\u3057\u3044 .dmi \u30D5\u30A1\u30A4\u30EB\u3092\u4F5C\u6210\u3057\u3066\u30D4\u30AF\u30BB\u30EB\u30A8\u30C7\u30A3\u30BF\u30FC\u3067\u958B\u304F","panel.secEnv":"\u30D7\u30ED\u30B8\u30A7\u30AF\u30C8\uFF06\u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3","panel.envDme":"\u4F7F\u7528\u4E2D\u306E .dme","panel.envDefines":"\u30DE\u30AF\u30ED\u5B9A\u7FA9 (-D)","panel.envDefinesTip":"\u30D7\u30EA\u30D7\u30ED\u30BB\u30C3\u30B5\u5B9A\u7FA9\uFF08SS13/TG \u7CFB\u306F\u81EA\u52D5\u3067 -D CBT \u3092\u4ED8\u4E0E\uFF09\u3002\u30AF\u30EA\u30C3\u30AF\u3057\u3066\u8A2D\u5B9A\u3002","panel.envLsp":"\u8A00\u8A9E\u30B5\u30FC\u30D0\u30FC","panel.envLspRestartTip":"\u30AF\u30EA\u30C3\u30AF\u3057\u3066 dmrun-lsp \u3092\u518D\u8D77\u52D5","panel.envLspDownloadTip":"\u30AF\u30EA\u30C3\u30AF\u3057\u3066\u30D3\u30EB\u30C9\u6E08\u307F DMRun \u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9","panel.actRestartLsp":"\u8A00\u8A9E\u30B5\u30FC\u30D0\u30FC\u3092\u518D\u8D77\u52D5","panel.actDownloadToolchain":"\u30C4\u30FC\u30EB\u30C1\u30A7\u30FC\u30F3\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9 / \u66F4\u65B0","panel.actSettings":"DMRun \u8A2D\u5B9A","panel.envWorldPort":"\u30EF\u30FC\u30EB\u30C9\u30DD\u30FC\u30C8","panel.envStudioPort":"Studio \u30DD\u30FC\u30C8","panel.envPortTip":"\u30AF\u30EA\u30C3\u30AF\u3057\u3066\u30DD\u30FC\u30C8\u756A\u53F7\uFF08\u4F8B: 8888\uFF09\u307E\u305F\u306F URL \u3092\u5909\u66F4","panel.envRuntime":"\u30B5\u30FC\u30D0\u30FC\u30E9\u30F3\u30BF\u30A4\u30E0 (dmrun)","panel.runtimeReady":"\u6E96\u5099\u5B8C\u4E86","panel.envRuntimeReadyTip":"dmrun \u30E9\u30F3\u30BF\u30A4\u30E0\u3092\u691C\u51FA\u6E08\u307F \u2014 \u30AF\u30EA\u30C3\u30AF\u3057\u3066\u8A2D\u5B9A\u3092\u958B\u304F","panel.envRuntimeDownloadTip":"\u30AF\u30EA\u30C3\u30AF\u3057\u3066\u30D3\u30EB\u30C9\u6E08\u307F DMRun \u30B5\u30FC\u30D0\u30FC\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9\uFF08\u30EA\u30DD\u30B8\u30C8\u30EA\u4E0D\u8981\uFF09","panel.actDownloadRuntime":"\u30B5\u30FC\u30D0\u30FC\u30E9\u30F3\u30BF\u30A4\u30E0\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9 / \u66F4\u65B0","port.worldTitle":"DMRun \u30EF\u30FC\u30EB\u30C9\u30B5\u30FC\u30D0\u30FC\u306E\u30DD\u30FC\u30C8 / URL \u3092\u8A2D\u5B9A","port.studioTitle":"DMRun Studio \u306E\u30DD\u30FC\u30C8 / URL \u3092\u8A2D\u5B9A","port.prompt":"\u30DD\u30FC\u30C8\u756A\u53F7\uFF08\u4F8B: 8888\uFF09\u307E\u305F\u306F\u5B8C\u5168\u306A URL \u3092\u5165\u529B\uFF08\u73FE\u5728: {current}\uFF09","port.invalid":"\u30DD\u30FC\u30C8\u307E\u305F\u306F URL \u304C\u7121\u52B9\u3067\u3059\uFF081\u301C65535 \u307E\u305F\u306F http(s)://\uFF09\u3002","port.updated":"DMRun \u306E\u63A5\u7D9A\u5148\u3092 {url} \u306B\u66F4\u65B0\u3057\u307E\u3057\u305F\u3002","runtime.downloadBtn":"DMRun \u30E9\u30F3\u30BF\u30A4\u30E0\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9","runtime.downloading":"DMRun \u30E9\u30F3\u30BF\u30A4\u30E0\u3092\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9\u4E2D ({platform})...","runtime.downloaded":"DMRun \u30E9\u30F3\u30BF\u30A4\u30E0\u3092 {file} \u306B\u30A4\u30F3\u30B9\u30C8\u30FC\u30EB\u3057\u307E\u3057\u305F\u3002","runtime.downloadFailed":"DMRun \u30E9\u30F3\u30BF\u30A4\u30E0\u306E\u30C0\u30A6\u30F3\u30ED\u30FC\u30C9\u306B\u5931\u6557\u3057\u307E\u3057\u305F: {error}","runtime.unsupported":"{platform} \u5411\u3051\u306E\u30D3\u30EB\u30C9\u6E08\u307F DMRun \u30E9\u30F3\u30BF\u30A4\u30E0\u304C\u3042\u308A\u307E\u305B\u3093\u3002`dmrun.binPath` \u3092\u8A2D\u5B9A\u3057\u3066\u304F\u3060\u3055\u3044\u3002","webClient.waiting":"{label} \u3092\u8D77\u52D5\u4E2D \u2014 \u6E96\u5099\u304C\u3067\u304D\u6B21\u7B2C {url} \u3092\u958B\u304D\u307E\u3059...","webClient.notResponding":"DMRun \u30EF\u30FC\u30EB\u30C9\u30B5\u30FC\u30D0\u30FC ({url}) \u304B\u3089\u5FDC\u7B54\u304C\u3042\u308A\u307E\u305B\u3093\u3002","webClient.launchBtn":"\u30EF\u30FC\u30EB\u30C9\u3092\u8D77\u52D5","webClient.openAnywayBtn":"\u305D\u306E\u307E\u307E\u958B\u304F"},MESSAGES_KO={"status.title":"DMRun \uC2A4\uD29C\uB514\uC624","status.tooltip":`\uD074\uB9AD\uD558\uC5EC DMRun Studio \uC5F4\uAE30 ({studioUrl})
LSP: {lspSummary}
\uD56B \uB9AC\uB85C\uB4DC: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: 'dmrun-lsp'\uB97C \uCC3E\uC744 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4. `cargo build --release -p dmrun-lsp`\uB85C \uBE4C\uB4DC\uD558\uAC70\uB098 `dmrun.lspPath`\uB97C \uC124\uC815\uD558\uC138\uC694.","lsp.notFoundShort":"dmrun-lsp \uC5C6\uC74C","lsp.started":"DMRun: \uC5B8\uC5B4 \uC11C\uBC84\uAC00 \uC2DC\uC791\uB418\uC5C8\uC2B5\uB2C8\uB2E4 ({name} {version}).","lsp.startFailed":"DMRun: dmrun-lsp \uC2DC\uC791 \uC2E4\uD328: {error}","dap.notFound":"DMRun: 'dmrun-dap'\uB97C \uCC3E\uC744 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4. `cargo build --release -p dmrun-lsp`\uB85C \uBE4C\uB4DC\uD558\uAC70\uB098 `dmrun.dapPath`\uB97C \uC124\uC815\uD558\uC138\uC694.","bin.notFound":"DMRun: 'dmrun' \uC2E4\uD589 \uD30C\uC77C\uC744 \uCC3E\uC744 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4. `cargo build --release -p dmrun`\uB85C \uBE4C\uB4DC\uD558\uAC70\uB098 `dmrun.binPath`\uB97C \uC124\uC815\uD558\uC138\uC694.","studio.notResponding":"DMRun Studio ({url})\uAC00 \uC751\uB2F5\uD558\uC9C0 \uC54A\uC2B5\uB2C8\uB2E4.","studio.launchBtn":"\uD130\uBBF8\uB110\uC5D0\uC11C dmrun studio \uC2E4\uD589","studio.openAnywayBtn":"\uADF8\uB798\uB3C4 URL \uC5F4\uAE30","studio.starting":"\uD130\uBBF8\uB110\uC5D0\uC11C DMRun Studio\uB97C \uC2DC\uC791\uD558\uB294 \uC911\uC785\uB2C8\uB2E4 \u2014 \uC900\uBE44\uB418\uBA74 {url}\uC5D0 \uC811\uC18D\uD558\uC138\uC694.","reload.forbidden":"DMRun \uD56B \uB9AC\uB85C\uB4DC\uAC00 \uAC70\uBD80\uB418\uC5C8\uC2B5\uB2C8\uB2E4 (HTTP 403). `dmrun.adminToken` (DMRUN_ADMIN_TOKEN)\uC744 \uD655\uC778\uD558\uC138\uC694.","reload.unavailable":"DMRun \uD56B \uB9AC\uB85C\uB4DC\uB97C \uC0AC\uC6A9\uD560 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4 (HTTP 404). \uC11C\uBC84\uB97C `--hot-reload` \uC635\uC158\uC73C\uB85C \uC2E4\uD589\uD558\uC138\uC694.","reload.httpFailed":"DMRun \uD56B \uB9AC\uB85C\uB4DC \uC2E4\uD328 (HTTP {status}): {body}","reload.failed":"DMRun \uD56B \uB9AC\uB85C\uB4DC \uC2E4\uD328 ({ms}): {error}","reload.success":"DMRun \uD56B \uB9AC\uB85C\uB4DC \uC644\uB8CC: {summary} ({ms}){suffix}","reload.rebootSuffix":" (\uAD6C\uC870 \uBCC0\uACBD {count}\uAC74\uC740 \uC7AC\uC2DC\uC791 \uD544\uC694)","reload.unreachable":"DMRun \uD56B \uB9AC\uB85C\uB4DC \uB300\uC0C1 {endpoint}\uC5D0 \uC5F0\uACB0\uD560 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4: {error}","reload.procs":"proc {count}\uAC1C","reload.assets":"\uC5D0\uC14B {count}\uAC1C","reload.skin":"\uC2A4\uD0A8","run.noDme":"DMRun: \uD604\uC7AC \uC791\uC5C5 \uC601\uC5ED\uC5D0\uC11C .dme \uD30C\uC77C\uC744 \uCC3E\uC744 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4.","run.pickDme":"\uD56B \uB9AC\uB85C\uB4DC \uBAA8\uB4DC\uB85C \uC2E4\uD589\uD560 .dme \uC6D4\uB4DC \uC120\uD0DD (--lenient --hot-reload)","tree.globalProcs":"\uC804\uC5ED \uD504\uB85C\uC2DC\uC800 (Global Procs)","tree.globalVars":"\uC804\uC5ED \uBCC0\uC218 (Global Vars)","tree.macros":"\uB9E4\uD06C\uB85C (#define)","tree.dmiGroup":"DMI \uC2A4\uD504\uB77C\uC774\uD2B8 \uC2DC\uD2B8 (.dmi)","tree.dmmGroup":"DMM \uB9F5 (.dmm)","tree.builtinsMsg":"DM \uC624\uBE0C\uC81D\uD2B8 \uD2B8\uB9AC: \uB0B4\uC7A5 \uD0C0\uC785/\uBA64\uBC84 {state}.","tree.inheritedMsg":"DM \uC624\uBE0C\uC81D\uD2B8 \uD2B8\uB9AC: \uC0C1\uC18D \uBA64\uBC84 {state}.","tree.shown":"\uD45C\uC2DC","tree.hidden":"\uC228\uAE40","tree.filterTitle":"DM \uC624\uBE0C\uC81D\uD2B8 \uD2B8\uB9AC \uD544\uD130","tree.filterPrompt":"\uD0C0\uC785 \uACBD\uB85C \uAC80\uC0C9\uC5B4\uB97C \uC785\uB825\uD558\uC138\uC694 (\uBE44\uC6B0\uBA74 \uCD08\uAE30\uD654)","tree.notInType":"\uCEE4\uC11C\uAC00 DM \uD0C0\uC785 \uC815\uC758 \uB0B4\uBD80\uC5D0 \uC788\uC9C0 \uC54A\uC2B5\uB2C8\uB2E4.","tree.assetsFilterTitle":"\uC791\uC5C5 \uC601\uC5ED \uC5D0\uC14B \uD544\uD130 (.dmi / .dmm)","tree.assetsFilterPrompt":"\uD30C\uC77C \uC774\uB984 \uAC80\uC0C9\uC5B4\uB97C \uC785\uB825\uD558\uC138\uC694 (\uBE44\uC6B0\uBA74 \uCD08\uAE30\uD654)","tree.gotoDef":"\uC815\uC758\uB85C \uC774\uB3D9","tree.openDmiEditor":"DMRun DMI \uC5D0\uB514\uD130\uC5D0\uC11C \uC5F4\uAE30","tree.previewDmm":"DMM \uB9F5 \uBBF8\uB9AC\uBCF4\uAE30","dmi.createLabel":"DMI \uB9CC\uB4E4\uAE30","dmi.pickDims":"DMI \uC140 \uD06C\uAE30 \uC120\uD0DD","dmi.dim32Desc":"\uD45C\uC900 SS13 \uD0C0\uC77C / \uC544\uC774\uD15C \uC544\uC774\uCF58","dmi.dim64Desc":"\uB300\uD615 \uC2A4\uD504\uB77C\uC774\uD2B8 / \uCC28\uB7C9 / \uBCF4\uC2A4","dmi.dim16Desc":"\uC18C\uD615 HUD / \uBBF8\uB2C8 \uC544\uC774\uCF58","dmi.dim48Desc":"\uD070 \uBAB9 / \uC911\uD615 \uAE30\uACC4","dmi.dimCustomLabel":"\uC0AC\uC6A9\uC790 \uC9C0\uC815...","dmi.dimCustomDesc":"\uC9C1\uC811 \uB108\uBE44\xD7\uB192\uC774 \uC785\uB825","dmi.dimCustomTitle":"\uC0AC\uC6A9\uC790 \uC9C0\uC815 DMI \uD06C\uAE30","dmi.dimCustomPrompt":"\uB108\uBE44x\uB192\uC774 \uD615\uC2DD\uC73C\uB85C \uC785\uB825 (\uC608: 32x64)","dmi.dimInvalid":"\uD06C\uAE30 \uD615\uC2DD\uC774 \uC62C\uBC14\uB974\uC9C0 \uC54A\uC2B5\uB2C8\uB2E4. \uB108\uBE44x\uB192\uC774 (\uC608: 32x32) \uD615\uC2DD\uC744 \uC0AC\uC6A9\uD558\uC138\uC694.","dmi.stateTitle":"\uCD08\uAE30 icon_state \uC774\uB984","dmi.statePrompt":"\uBE44\uC6CC \uB450\uBA74 \uAE30\uBCF8 \uBE48 \uC0C1\uD0DC\uB85C \uC0DD\uC131\uB429\uB2C8\uB2E4","dmi.pickDirs":"\uBC29\uD5A5 \uC218 \uC120\uD0DD","dmi.dir1Desc":"1\uBC29\uD5A5 (\uB0A8\uCABD)","dmi.dir4Desc":"4\uBC29\uD5A5 (\uB0A8, \uBD81, \uB3D9, \uC11C)","dmi.dir8Desc":"8\uBC29\uD5A5 (\uB300\uAC01\uC120 \uD3EC\uD568)","dmi.createFailed":"DMI \uC0DD\uC131 \uC2E4\uD328: {error}","dmi.copiedSnippet":'"{target}" DM \uC544\uC774\uCF58 \uC2A4\uB2C8\uD3AB\uC744 \uBCF5\uC0AC\uD588\uC2B5\uB2C8\uB2E4',"dmi.saveReloadFailed":"DMI \uC800\uC7A5 \uBC0F \uD56B \uB9AC\uB85C\uB4DC \uC2E4\uD328: {error}","dmi.importLabel":"\uD604\uC7AC \uD504\uB808\uC784\uC73C\uB85C \uAC00\uC838\uC624\uAE30","dmi.importFailed":"\uC774\uBBF8\uC9C0 \uC77D\uAE30 \uC2E4\uD328: {error}","dmi.exportLabel":"PNG \uB0B4\uBCF4\uB0B4\uAE30","dmi.exportedPng":"{file}(\uC73C)\uB85C PNG\uB97C \uB0B4\uBCF4\uB0C8\uC2B5\uB2C8\uB2E4","dmi.exportFailed":"PNG \uB0B4\uBCF4\uB0B4\uAE30 \uC2E4\uD328: {error}","dmm.panelTitle":"\uB9F5: {name}","dmm.openLabel":"DMM \uB9F5 \uBBF8\uB9AC\uBCF4\uAE30","dmm.noDef":"DMRun: {path}\uC758 \uC815\uC758\uB97C \uCC3E\uC744 \uC218 \uC5C6\uC2B5\uB2C8\uB2E4","web.dmi.loading":"DMI \uBD88\uB7EC\uC624\uB294 \uC911...","web.dmi.copySnippet":"DM \uCF54\uB4DC \uBCF5\uC0AC","web.dmi.copySnippetTip":"icon \uBC0F icon_state DM \uC2A4\uB2C8\uD3AB \uBCF5\uC0AC","web.dmi.importPng":"PNG \uAC00\uC838\uC624\uAE30","web.dmi.importPngTip":"\uD604\uC7AC \uD504\uB808\uC784\uC73C\uB85C PNG \uAC00\uC838\uC624\uAE30","web.dmi.exportPng":"PNG \uB0B4\uBCF4\uB0B4\uAE30","web.dmi.exportPngTip":"\uD604\uC7AC \uD504\uB808\uC784\uC744 PNG\uB85C \uC800\uC7A5","web.dmi.saveReload":"\uC800\uC7A5 \uBC0F \uD56B \uB9AC\uB85C\uB4DC","web.dmi.saveReloadTip":"DMI\uB97C \uC800\uC7A5\uD558\uACE0 DMRun \uC11C\uBC84\uB97C \uC989\uC2DC \uB9AC\uB85C\uB4DC","web.dmi.filterPlaceholder":"icon_state \uAC80\uC0C9...","web.dmi.addState":"+ \uC0C1\uD0DC","web.dmi.dupState":"\uBCF5\uC81C","web.dmi.delState":"\uC0AD\uC81C","web.dmi.moveUp":"\uC704\uB85C \uC774\uB3D9","web.dmi.moveDown":"\uC544\uB798\uB85C \uC774\uB3D9","web.dmi.pencil":"\uC5F0\uD544","web.dmi.eraser":"\uC9C0\uC6B0\uAC1C","web.dmi.fill":"\uCC44\uC6B0\uAE30","web.dmi.dropper":"\uC2A4\uD3EC\uC774\uB4DC","web.dmi.line":"\uC120","web.dmi.rect":"\uC0AC\uAC01\uD615","web.dmi.undo":"\uC2E4\uD589 \uCDE8\uC18C","web.dmi.redo":"\uB2E4\uC2DC \uC2E4\uD589","web.dmi.mirrorX":"\uC88C\uC6B0 \uB300\uCE6D","web.dmi.mirrorY":"\uC0C1\uD558 \uB300\uCE6D","web.dmi.grid":"\uACA9\uC790","web.dmi.onion":"\uC5B4\uB2C8\uC5B8 \uC2A4\uD0A8","web.dmi.flipH":"\uC218\uD3C9 \uB4A4\uC9D1\uAE30","web.dmi.flipV":"\uC218\uC9C1 \uB4A4\uC9D1\uAE30","web.dmi.rotCW":"90\xB0 \uD68C\uC804","web.dmi.clear":"\uC9C0\uC6B0\uAE30","web.dmi.zoom":"\uD655\uB300","web.dmi.ready":"\uC900\uBE44\uB428 (DMRun \uC21C\uC218 Rust \uBB34\uC190\uC2E4 DMI \uCF54\uB371)","web.dmi.unsaved":"\uC800\uC7A5\uB418\uC9C0 \uC54A\uC740 \uBCC0\uACBD \uC0AC\uD56D (Ctrl+S\uB85C \uC800\uC7A5)","web.dmi.savingReload":"\uC800\uC7A5 \uBC0F \uD56B \uB9AC\uB85C\uB4DC \uC911...","web.dmi.loaded":"\uBD88\uB7EC\uC634 ({bytes} B)","web.dmi.saved":"\uC800\uC7A5\uB428 ({bytes} B, {count}\uAC1C \uC0C1\uD0DC)","web.dmi.animPreview":"\uC560\uB2C8\uBA54\uC774\uC158 \uBBF8\uB9AC\uBCF4\uAE30","web.dmi.pause":"\uC77C\uC2DC \uC815\uC9C0","web.dmi.play":"\uC7AC\uC0DD","web.dmi.frameLabel":"\uD504\uB808\uC784 {cur}/{total}","web.dmi.dirLabel":"\uBC29\uD5A5: {label} ({byond})","web.dmi.direction":"\uBC29\uD5A5","web.dmi.dir1":"1\uBC29\uD5A5","web.dmi.dir4":"4\uBC29\uD5A5","web.dmi.dir8":"8\uBC29\uD5A5","web.dmi.stateProps":"\uC0C1\uD0DC \uC18D\uC131","web.dmi.name":"\uC774\uB984","web.dmi.loop":"\uBC18\uBCF5","web.dmi.hotspot":"\uD56B\uC2A4\uD31F","web.dmi.rewind":"\uC655\uBCF5 \uC7AC\uC0DD","web.dmi.movement":"\uC774\uB3D9 \uC0C1\uD0DC","web.dmi.addFrame":"+ \uD504\uB808\uC784","web.dmi.dupFrame":"\uD504\uB808\uC784 \uBCF5\uC81C","web.dmi.delFrame":"\uD504\uB808\uC784 \uC0AD\uC81C","web.dmi.colorPalette":"\uC0C9\uC0C1 \uBC0F \uD314\uB808\uD2B8","web.dmi.sheetColors":"\uC2DC\uD2B8 \uC0C9\uC0C1","web.dmi.stateCount":"{count}\uAC1C \uC0C1\uD0DC","web.dmi.sheetDims":"{w}\xD7{h} (\uC2DC\uD2B8 {sw}\xD7{sh})","web.dmi.defaultEmptyState":"(\uAE30\uBCF8 \uBE48 \uC0C1\uD0DC)","web.dmi.delayTip":"\uD504\uB808\uC784 \uC9C0\uC5F0 (0.1\uCD08 \uB2E8\uC704, 1 = 100ms)","web.dmi.dirS":"\uB0A8","web.dmi.dirN":"\uBD81","web.dmi.dirE":"\uB3D9","web.dmi.dirW":"\uC11C","web.dmi.dirSE":"\uB0A8\uB3D9","web.dmi.dirSW":"\uB0A8\uC11C","web.dmi.dirNE":"\uBD81\uB3D9","web.dmi.dirNW":"\uBD81\uC11C","web.dmm.loading":"\uB9F5 \uBC0F \uC2A4\uD504\uB77C\uC774\uD2B8 \uBD88\uB7EC\uC624\uB294 \uC911...","web.dmm.openRaw":"\uC6D0\uBCF8 .dmm \uC5F4\uAE30","web.dmm.zoom":"\uD655\uB300","web.dmm.fit":"\uD654\uBA74 \uB9DE\uCDA4","web.dmm.reset1x":"100%","web.dmm.panMode":"\uC774\uB3D9","web.dmm.panHint":"\uD720: \uD655\uB300/\uCD95\uC18C \xB7 \uC6B0/\uAC00\uC6B4\uB370 \uB4DC\uB798\uADF8 \uB610\uB294 Space+\uB4DC\uB798\uADF8: \uC774\uB3D9 \xB7 \uD074\uB9AD: \uD0C0\uC77C \uAC80\uC0AC","web.dmm.layerArea":"\uAD6C\uC5ED","web.dmm.layerTurf":"\uC9C0\uD615","web.dmm.layerObj":"\uC624\uBE0C\uC81D\uD2B8","web.dmm.layerMob":"\uBAB9","web.dmm.layerHelper":"\uD5EC\uD37C","web.dmm.layerGrid":"\uACA9\uC790","web.dmm.minimap":"\uBBF8\uB2C8\uB9F5","web.dmm.spritesProgress":"\uC2A4\uD504\uB77C\uC774\uD2B8: {loaded}/{total}","web.dmm.spritesReady":"DMI {total}\uAC1C \uB85C\uB4DC\uB428","web.dmm.noDme":".dme \uBBF8\uC778\uB371\uC2F1 (\uC0C9\uC0C1 \uB300\uCCB4 \uBAA8\uB4DC)","web.dmm.openDmi":"DMI \uD3B8\uC9D1","web.dmm.searchTitle":"\uB9F5 \uD504\uB9AC\uD339 \uAC80\uC0C9","web.dmm.searchBtn":"\uCC3E\uAE30","web.dmm.clearSearch":"\uC9C0\uC6B0\uAE30","web.dmm.legend":"\uBC94\uB840","web.dmm.clickHint":"\uB9F5\uC758 \uD0C0\uC77C\uC744 \uD074\uB9AD\uD558\uC5EC \uC2A4\uD504\uB77C\uC774\uD2B8, \uD504\uB9AC\uD339 \uC2A4\uD0DD \uBC0F \uBCC0\uC218 \uC7AC\uC815\uC758\uB97C \uD655\uC778\uD558\uC138\uC694.","web.dmm.counts":"turf {turfs} \xB7 obj {objs} \xB7 mob {mobs}","web.dmm.tileHeader":"\uD0C0\uC77C ({x}, {y}, {z}) \xB7 \uD0A4={key}","web.dmm.gotoTip":"\uD074\uB9AD\uD558\uC5EC DM \uC815\uC758\uB85C \uC774\uB3D9","web.dmm.searchHeader":"\uAC80\uC0C9 '{query}': {count}\uAC74 \uC77C\uCE58","web.dmm.errorPrefix":"\uC624\uB958: ","toolchain.downloadBtn":"\uD234\uCCB4\uC778 \uB2E4\uC6B4\uB85C\uB4DC","toolchain.selectBtn":"\uBC14\uC774\uB108\uB9AC \uCC3E\uAE30...","toolchain.downloading":"DMRun \uD234\uCCB4\uC778 \uB2E4\uC6B4\uB85C\uB4DC \uC911 ({platform})...","toolchain.downloaded":"DMRun \uD234\uCCB4\uC778\uC774 {dir}\uC5D0 \uC124\uCE58\uB418\uC5C8\uC2B5\uB2C8\uB2E4. \uC5B8\uC5B4 \uC11C\uBC84\uB97C \uC7AC\uC2DC\uC791\uD569\uB2C8\uB2E4...","toolchain.downloadFailed":"DMRun \uD234\uCCB4\uC778 \uB2E4\uC6B4\uB85C\uB4DC \uC2E4\uD328: {error}","toolchain.unsupported":"{platform}\uC6A9 \uC0AC\uC804 \uBE4C\uB4DC DMRun \uD234\uCCB4\uC778\uC774 \uC5C6\uC2B5\uB2C8\uB2E4. `cargo build --release -p dmrun-lsp`\uB85C \uBE4C\uB4DC\uD558\uAC70\uB098 `dmrun.lspPath`\uB97C \uC124\uC815\uD558\uC138\uC694.","dme.selectPlaceholder":"DMRun LSP, \uC2E4\uD589 \uBC0F \uB514\uBC84\uADF8\uC5D0 \uC0AC\uC6A9\uD560 .dme \uD504\uB85C\uC81D\uD2B8 \uC120\uD0DD","panel.noDme":".dme \uC5C6\uC74C","panel.none":"\uC5C6\uC74C","panel.autoTag":"\uC790\uB3D9","panel.lspRunning":"\uC2E4\uD589 \uC911","panel.lspStarting":"\uC2DC\uC791 \uC911...","panel.lspStopped":"\uC911\uC9C0\uB428","panel.lspMissing":"\uC124\uCE58 \uC548 \uB428","panel.secActions":"\uBE60\uB978 \uC791\uC5C5","panel.actRunWorld":"\uC6D4\uB4DC \uC2E4\uD589 (\uD56B \uB9AC\uB85C\uB4DC)","panel.actRunWorldTip":"--lenient --hot-reload \uBC0F \uD604\uC7AC \uC815\uC758\uB85C \uC11C\uBC84\uB97C \uC2E4\uD589\uD558\uACE0 \uC900\uBE44\uB418\uBA74 \uBE0C\uB77C\uC6B0\uC800\uB85C \uC6F9 \uD074\uB77C\uC774\uC5B8\uD2B8\uB97C \uC5FD\uB2C8\uB2E4","panel.actOpenWebClient":"\uC6F9 \uD074\uB77C\uC774\uC5B8\uD2B8 \uC5F4\uAE30","panel.actOpenWebClientTip":"\uC2E4\uD589 \uC911\uC778 DMRun \uC6D4\uB4DC\uB97C \uBE0C\uB77C\uC6B0\uC800\uC5D0\uC11C \uC5FD\uB2C8\uB2E4 (WebGPU \uC9C0\uC6D0\uC744 \uC704\uD574 \uC678\uBD80 \uBE0C\uB77C\uC6B0\uC800 \uAD8C\uC7A5)","panel.browserExternal":"\uC678\uBD80 \uBE0C\uB77C\uC6B0\uC800","panel.browserBuiltin":"VS Code","panel.actDebugWorld":"\uC6D4\uB4DC \uB514\uBC84\uADF8 (F5)","panel.actDebugWorldTip":"\uC911\uB2E8\uC810\uACFC \uD604\uC7AC \uC815\uC758\uB85C DMRun DAP \uB514\uBC84\uAC70 \uC2DC\uC791","panel.actHotReload":"\uC11C\uBC84 \uD56B \uB9AC\uB85C\uB4DC","panel.actOpenStudio":"DMRun Studio \uC5F4\uAE30","panel.actPreviewDmm":"DMM \uB9F5 \uBBF8\uB9AC\uBCF4\uAE30","panel.actPreviewDmmTip":"\uC804\uCCB4 \uC544\uC774\uCF58 \uB300\uD654\uD615 DMM \uB9F5 \uBDF0\uC5B4 \uC5F4\uAE30","panel.actCreateDmi":"\uC0C8 DMI \uC2A4\uD504\uB77C\uC774\uD2B8 \uC2DC\uD2B8","panel.actCreateDmiTip":"\uC0C8 .dmi \uD30C\uC77C\uC744 \uC0DD\uC131\uD558\uACE0 \uD53D\uC140 \uC5D0\uB514\uD130 \uC5F4\uAE30","panel.secEnv":"\uD504\uB85C\uC81D\uD2B8 \uBC0F \uD234\uCCB4\uC778","panel.envDme":"\uD65C\uC131 .dme","panel.envDefines":"\uB9E4\uD06C\uB85C \uC815\uC758 (-D)","panel.envDefinesTip":"\uC804\uCC98\uB9AC\uAE30 \uC815\uC758 (SS13/TG \uCF54\uB4DC\uBCA0\uC774\uC2A4\uB294 \uC790\uB3D9\uC73C\uB85C -D CBT \uD3EC\uD568). \uD074\uB9AD\uD558\uC5EC \uC124\uC815.","panel.envLsp":"\uC5B8\uC5B4 \uC11C\uBC84","panel.envLspRestartTip":"\uD074\uB9AD\uD558\uC5EC dmrun-lsp \uC7AC\uC2DC\uC791","panel.envLspDownloadTip":"\uD074\uB9AD\uD558\uC5EC \uC0AC\uC804 \uBE4C\uB4DC DMRun \uD234\uCCB4\uC778 \uB2E4\uC6B4\uB85C\uB4DC","panel.actRestartLsp":"\uC5B8\uC5B4 \uC11C\uBC84 \uC7AC\uC2DC\uC791","panel.actDownloadToolchain":"\uD234\uCCB4\uC778 \uB2E4\uC6B4\uB85C\uB4DC / \uC5C5\uB370\uC774\uD2B8","panel.actSettings":"DMRun \uC124\uC815","panel.envWorldPort":"\uC6D4\uB4DC \uD3EC\uD2B8","panel.envStudioPort":"Studio \uD3EC\uD2B8","panel.envPortTip":"\uD074\uB9AD\uD558\uC5EC \uD3EC\uD2B8 \uBC88\uD638(\uC608: 8888) \uB610\uB294 \uC804\uCCB4 URL \uBCC0\uACBD","panel.envRuntime":"\uC11C\uBC84 \uB7F0\uD0C0\uC784 (dmrun)","panel.runtimeReady":"\uC900\uBE44\uB428","panel.envRuntimeReadyTip":"dmrun \uB7F0\uD0C0\uC784 \uD655\uC778\uB428 \u2014 \uD074\uB9AD\uD558\uC5EC \uC124\uC815 \uC5F4\uAE30","panel.envRuntimeDownloadTip":"\uD074\uB9AD\uD558\uC5EC \uC0AC\uC804 \uBE4C\uB4DC DMRun \uC11C\uBC84 \uB7F0\uD0C0\uC784 \uB2E4\uC6B4\uB85C\uB4DC (\uC800\uC7A5\uC18C \uBD88\uD544\uC694)","panel.actDownloadRuntime":"\uC11C\uBC84 \uB7F0\uD0C0\uC784 \uB2E4\uC6B4\uB85C\uB4DC / \uC5C5\uB370\uC774\uD2B8","port.worldTitle":"DMRun \uC6D4\uB4DC \uC11C\uBC84 \uD3EC\uD2B8 / URL \uC124\uC815","port.studioTitle":"DMRun Studio \uD3EC\uD2B8 / URL \uC124\uC815","port.prompt":"\uD3EC\uD2B8 \uBC88\uD638(\uC608: 8888) \uB610\uB294 \uC804\uCCB4 URL\uC744 \uC785\uB825\uD558\uC138\uC694 (\uD604\uC7AC: {current})","port.invalid":"\uC62C\uBC14\uB974\uC9C0 \uC54A\uC740 \uD3EC\uD2B8 \uB610\uB294 URL\uC785\uB2C8\uB2E4 (1~65535 \uB610\uB294 http(s)://).","port.updated":"DMRun \uC8FC\uC18C\uAC00 {url}(\uC73C)\uB85C \uC5C5\uB370\uC774\uD2B8\uB418\uC5C8\uC2B5\uB2C8\uB2E4.","runtime.downloadBtn":"DMRun \uB7F0\uD0C0\uC784 \uB2E4\uC6B4\uB85C\uB4DC","runtime.downloading":"DMRun \uB7F0\uD0C0\uC784 \uB2E4\uC6B4\uB85C\uB4DC \uC911 ({platform})...","runtime.downloaded":"DMRun \uC11C\uBC84 \uB7F0\uD0C0\uC784\uC774 {file}\uC5D0 \uC124\uCE58\uB418\uC5C8\uC2B5\uB2C8\uB2E4.","runtime.downloadFailed":"DMRun \uB7F0\uD0C0\uC784 \uB2E4\uC6B4\uB85C\uB4DC \uC2E4\uD328: {error}","runtime.unsupported":"{platform}\uC6A9 \uC0AC\uC804 \uBE4C\uB4DC DMRun \uB7F0\uD0C0\uC784\uC774 \uC5C6\uC2B5\uB2C8\uB2E4. `dmrun.binPath`\uB97C \uC124\uC815\uD558\uC138\uC694.","webClient.waiting":"{label} \uC2DC\uC791 \uC911 \u2014 \uC900\uBE44\uB418\uBA74 {url}\uC744(\uB97C) \uC5FD\uB2C8\uB2E4...","webClient.notResponding":"DMRun \uC6D4\uB4DC \uC11C\uBC84 ({url})\uAC00 \uC751\uB2F5\uD558\uC9C0 \uC54A\uC2B5\uB2C8\uB2E4.","webClient.launchBtn":"\uC9C0\uAE08 \uC6D4\uB4DC \uC2E4\uD589","webClient.openAnywayBtn":"\uADF8\uB798\uB3C4 \uC5F4\uAE30"},MESSAGES_RU={"status.title":"DMRun \u0421\u0442\u0443\u0434\u0438\u044F","status.tooltip":`\u041E\u0442\u043A\u0440\u044B\u0442\u044C DMRun Studio ({studioUrl})
LSP: {lspSummary}
\u0413\u043E\u0440\u044F\u0447\u0430\u044F \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0430: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: \u043D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u043D\u0430\u0439\u0442\u0438 'dmrun-lsp'. \u0421\u043E\u0431\u0435\u0440\u0438\u0442\u0435 (`cargo build --release -p dmrun-lsp`) \u0438\u043B\u0438 \u0437\u0430\u0434\u0430\u0439\u0442\u0435 `dmrun.lspPath`.","lsp.notFoundShort":"dmrun-lsp \u043D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D","lsp.started":"DMRun: \u044F\u0437\u044B\u043A\u043E\u0432\u043E\u0439 \u0441\u0435\u0440\u0432\u0435\u0440 \u0437\u0430\u043F\u0443\u0449\u0435\u043D ({name} {version}).","lsp.startFailed":"DMRun: \u043E\u0448\u0438\u0431\u043A\u0430 \u0437\u0430\u043F\u0443\u0441\u043A\u0430 dmrun-lsp: {error}","dap.notFound":"DMRun: \u043D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u043D\u0430\u0439\u0442\u0438 'dmrun-dap'. \u0421\u043E\u0431\u0435\u0440\u0438\u0442\u0435 `cargo build --release -p dmrun-lsp` \u0438\u043B\u0438 \u0437\u0430\u0434\u0430\u0439\u0442\u0435 `dmrun.dapPath`.","bin.notFound":"DMRun: \u043D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u043D\u0430\u0439\u0442\u0438 'dmrun'. \u0421\u043E\u0431\u0435\u0440\u0438\u0442\u0435 `cargo build --release -p dmrun` \u0438\u043B\u0438 \u0437\u0430\u0434\u0430\u0439\u0442\u0435 `dmrun.binPath`.","studio.notResponding":"DMRun Studio \u043D\u0435 \u043E\u0442\u0432\u0435\u0447\u0430\u0435\u0442 \u043F\u043E \u0430\u0434\u0440\u0435\u0441\u0443 {url}.","studio.launchBtn":"\u0417\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u044C dmrun studio \u0432 \u0442\u0435\u0440\u043C\u0438\u043D\u0430\u043B\u0435","studio.openAnywayBtn":"\u0412\u0441\u0451 \u0440\u0430\u0432\u043D\u043E \u043E\u0442\u043A\u0440\u044B\u0442\u044C URL","studio.starting":"DMRun Studio \u0437\u0430\u043F\u0443\u0441\u043A\u0430\u0435\u0442\u0441\u044F \u0432 \u0442\u0435\u0440\u043C\u0438\u043D\u0430\u043B\u0435 \u2014 \u043E\u0442\u043A\u0440\u043E\u0439\u0442\u0435 {url}, \u043A\u043E\u0433\u0434\u0430 \u0431\u0443\u0434\u0435\u0442 \u0433\u043E\u0442\u043E\u0432\u043E.","reload.forbidden":"\u0413\u043E\u0440\u044F\u0447\u0430\u044F \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0430 \u043E\u0442\u043A\u043B\u043E\u043D\u0435\u043D\u0430 (HTTP 403). \u041F\u0440\u043E\u0432\u0435\u0440\u044C\u0442\u0435 `dmrun.adminToken` (DMRUN_ADMIN_TOKEN).","reload.unavailable":"\u0413\u043E\u0440\u044F\u0447\u0430\u044F \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0430 \u043D\u0435\u0434\u043E\u0441\u0442\u0443\u043F\u043D\u0430 (HTTP 404). \u0417\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u0435 \u0441\u0435\u0440\u0432\u0435\u0440 \u0441 \u0444\u043B\u0430\u0433\u043E\u043C `--hot-reload`.","reload.httpFailed":"\u041E\u0448\u0438\u0431\u043A\u0430 \u0433\u043E\u0440\u044F\u0447\u0435\u0439 \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0438 (HTTP {status}): {body}","reload.failed":"\u041E\u0448\u0438\u0431\u043A\u0430 \u0433\u043E\u0440\u044F\u0447\u0435\u0439 \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0438 ({ms}): {error}","reload.success":"\u0413\u043E\u0440\u044F\u0447\u0430\u044F \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0430: {summary} \u0437\u0430 {ms}{suffix}","reload.rebootSuffix":" (\u0441\u0442\u0440\u0443\u043A\u0442\u0443\u0440\u043D\u044B\u0445 \u0438\u0437\u043C\u0435\u043D\u0435\u043D\u0438\u0439, \u0442\u0440\u0435\u0431\u0443\u044E\u0449\u0438\u0445 \u043F\u0435\u0440\u0435\u0437\u0430\u043F\u0443\u0441\u043A\u0430: {count})","reload.unreachable":"\u041D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u043F\u043E\u0434\u043A\u043B\u044E\u0447\u0438\u0442\u044C\u0441\u044F \u043A {endpoint}: {error}","reload.procs":"proc: {count}","reload.assets":"\u0440\u0435\u0441\u0443\u0440\u0441\u043E\u0432: {count}","reload.skin":"\u0441\u043A\u0438\u043D","run.noDme":"DMRun: \u0432 \u0442\u0435\u043A\u0443\u0449\u0435\u043C \u043F\u0440\u043E\u0435\u043A\u0442\u0435 \u043D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D \u0444\u0430\u0439\u043B .dme.","run.pickDme":"\u0412\u044B\u0431\u0435\u0440\u0438\u0442\u0435 \u043C\u0438\u0440 .dme \u0434\u043B\u044F \u0437\u0430\u043F\u0443\u0441\u043A\u0430 \u0441 DMRun (--lenient --hot-reload)","tree.globalProcs":"\u0413\u043B\u043E\u0431\u0430\u043B\u044C\u043D\u044B\u0435 proc","tree.globalVars":"\u0413\u043B\u043E\u0431\u0430\u043B\u044C\u043D\u044B\u0435 \u043F\u0435\u0440\u0435\u043C\u0435\u043D\u043D\u044B\u0435","tree.macros":"\u041C\u0430\u043A\u0440\u043E\u0441\u044B (#define)","tree.dmiGroup":"\u0421\u043F\u0440\u0430\u0439\u0442-\u043B\u0438\u0441\u0442\u044B DMI (.dmi)","tree.dmmGroup":"\u041A\u0430\u0440\u0442\u044B DMM (.dmm)","tree.builtinsMsg":"\u0414\u0435\u0440\u0435\u0432\u043E \u043E\u0431\u044A\u0435\u043A\u0442\u043E\u0432 DM: \u0432\u0441\u0442\u0440\u043E\u0435\u043D\u043D\u044B\u0435 \u0442\u0438\u043F\u044B \u0438 \u0447\u043B\u0435\u043D\u044B \u2014 {state}.","tree.inheritedMsg":"\u0414\u0435\u0440\u0435\u0432\u043E \u043E\u0431\u044A\u0435\u043A\u0442\u043E\u0432 DM: \u0443\u043D\u0430\u0441\u043B\u0435\u0434\u043E\u0432\u0430\u043D\u043D\u044B\u0435 \u0447\u043B\u0435\u043D\u044B \u2014 {state}.","tree.shown":"\u043F\u043E\u043A\u0430\u0437\u0430\u043D\u044B","tree.hidden":"\u0441\u043A\u0440\u044B\u0442\u044B","tree.filterTitle":"\u0424\u0438\u043B\u044C\u0442\u0440 \u0434\u0435\u0440\u0435\u0432\u0430 \u043E\u0431\u044A\u0435\u043A\u0442\u043E\u0432 DM","tree.filterPrompt":"\u0412\u0432\u0435\u0434\u0438\u0442\u0435 \u0447\u0430\u0441\u0442\u044C \u043F\u0443\u0442\u0438 \u0442\u0438\u043F\u0430 (\u043F\u0443\u0441\u0442\u043E \u2014 \u0441\u0431\u0440\u043E\u0441\u0438\u0442\u044C \u0444\u0438\u043B\u044C\u0442\u0440)","tree.notInType":"\u041A\u0443\u0440\u0441\u043E\u0440 \u043D\u0430\u0445\u043E\u0434\u0438\u0442\u0441\u044F \u0432\u043D\u0435 \u043E\u043F\u0440\u0435\u0434\u0435\u043B\u0435\u043D\u0438\u044F \u0442\u0438\u043F\u0430 DM.","tree.assetsFilterTitle":"\u0424\u0438\u043B\u044C\u0442\u0440 \u0440\u0435\u0441\u0443\u0440\u0441\u043E\u0432 \u043F\u0440\u043E\u0435\u043A\u0442\u0430 (.dmi / .dmm)","tree.assetsFilterPrompt":"\u0412\u0432\u0435\u0434\u0438\u0442\u0435 \u0447\u0430\u0441\u0442\u044C \u0438\u043C\u0435\u043D\u0438 \u0444\u0430\u0439\u043B\u0430 (\u043F\u0443\u0441\u0442\u043E \u2014 \u0441\u0431\u0440\u043E\u0441\u0438\u0442\u044C)","tree.gotoDef":"\u041F\u0435\u0440\u0435\u0439\u0442\u0438 \u043A \u043E\u043F\u0440\u0435\u0434\u0435\u043B\u0435\u043D\u0438\u044E","tree.openDmiEditor":"\u041E\u0442\u043A\u0440\u044B\u0442\u044C \u0432 \u0440\u0435\u0434\u0430\u043A\u0442\u043E\u0440\u0435 DMI DMRun","tree.previewDmm":"\u041F\u0440\u043E\u0441\u043C\u043E\u0442\u0440\u0435\u0442\u044C \u043A\u0430\u0440\u0442\u0443 DMM","dmi.createLabel":"\u0421\u043E\u0437\u0434\u0430\u0442\u044C DMI","dmi.pickDims":"\u0412\u044B\u0431\u0435\u0440\u0438\u0442\u0435 \u0440\u0430\u0437\u043C\u0435\u0440 \u044F\u0447\u0435\u0439\u043A\u0438 DMI","dmi.dim32Desc":"\u0421\u0442\u0430\u043D\u0434\u0430\u0440\u0442\u043D\u044B\u0439 \u0442\u0430\u0439\u043B / \u043F\u0440\u0435\u0434\u043C\u0435\u0442 SS13","dmi.dim64Desc":"\u041A\u0440\u0443\u043F\u043D\u044B\u0439 \u0441\u043F\u0440\u0430\u0439\u0442 / \u0442\u0440\u0430\u043D\u0441\u043F\u043E\u0440\u0442 / \u0431\u043E\u0441\u0441","dmi.dim16Desc":"\u041C\u0430\u043B\u044B\u0439 HUD / \u043C\u0438\u043D\u0438-\u0438\u043A\u043E\u043D\u043A\u0430","dmi.dim48Desc":"\u0412\u044B\u0441\u043E\u043A\u0438\u0439 \u043C\u043E\u0431 / \u0441\u0440\u0435\u0434\u043D\u044F\u044F \u043C\u0430\u0448\u0438\u043D\u0430","dmi.dimCustomLabel":"\u0421\u0432\u043E\u0439 \u0440\u0430\u0437\u043C\u0435\u0440...","dmi.dimCustomDesc":"\u0423\u043A\u0430\u0437\u0430\u0442\u044C \u0448\u0438\u0440\u0438\u043D\u0443\xD7\u0432\u044B\u0441\u043E\u0442\u0443 \u0432\u0440\u0443\u0447\u043D\u0443\u044E","dmi.dimCustomTitle":"\u041F\u043E\u043B\u044C\u0437\u043E\u0432\u0430\u0442\u0435\u043B\u044C\u0441\u043A\u0438\u0439 \u0440\u0430\u0437\u043C\u0435\u0440 DMI","dmi.dimCustomPrompt":"\u0412\u0432\u0435\u0434\u0438\u0442\u0435 \u0428\u0418\u0420\u0418\u041D\u0410x\u0412\u042B\u0421\u041E\u0422\u0410 (\u043D\u0430\u043F\u0440\u0438\u043C\u0435\u0440 32x64)","dmi.dimInvalid":"\u041D\u0435\u0432\u0435\u0440\u043D\u044B\u0439 \u0444\u043E\u0440\u043C\u0430\u0442. \u0418\u0441\u043F\u043E\u043B\u044C\u0437\u0443\u0439\u0442\u0435 \u0428\u0418\u0420\u0418\u041D\u0410x\u0412\u042B\u0421\u041E\u0422\u0410 (\u043D\u0430\u043F\u0440\u0438\u043C\u0435\u0440 32x32).","dmi.stateTitle":"\u0418\u043C\u044F \u043D\u0430\u0447\u0430\u043B\u044C\u043D\u043E\u0433\u043E icon_state","dmi.statePrompt":"\u041E\u0441\u0442\u0430\u0432\u044C\u0442\u0435 \u043F\u0443\u0441\u0442\u044B\u043C \u0434\u043B\u044F \u0441\u043E\u0441\u0442\u043E\u044F\u043D\u0438\u044F \u043F\u043E \u0443\u043C\u043E\u043B\u0447\u0430\u043D\u0438\u044E","dmi.pickDirs":"\u0412\u044B\u0431\u0435\u0440\u0438\u0442\u0435 \u0447\u0438\u0441\u043B\u043E \u043D\u0430\u043F\u0440\u0430\u0432\u043B\u0435\u043D\u0438\u0439","dmi.dir1Desc":"1 \u043D\u0430\u043F\u0440\u0430\u0432\u043B\u0435\u043D\u0438\u0435 (\u042E\u0433)","dmi.dir4Desc":"4 \u043D\u0430\u043F\u0440\u0430\u0432\u043B\u0435\u043D\u0438\u044F (\u042E, \u0421, \u0412, \u0417)","dmi.dir8Desc":"8 \u043D\u0430\u043F\u0440\u0430\u0432\u043B\u0435\u043D\u0438\u0439 (\u0432\u043A\u043B\u044E\u0447\u0430\u044F \u0434\u0438\u0430\u0433\u043E\u043D\u0430\u043B\u0438)","dmi.createFailed":"\u041D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u0441\u043E\u0437\u0434\u0430\u0442\u044C DMI: {error}","dmi.copiedSnippet":'\u0421\u043A\u043E\u043F\u0438\u0440\u043E\u0432\u0430\u043D \u0444\u0440\u0430\u0433\u043C\u0435\u043D\u0442 DM-\u043A\u043E\u0434\u0430 \u0434\u043B\u044F "{target}"',"dmi.saveReloadFailed":"\u041E\u0448\u0438\u0431\u043A\u0430 \u0441\u043E\u0445\u0440\u0430\u043D\u0435\u043D\u0438\u044F \u0438 \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0438 DMI: {error}","dmi.importLabel":"\u0418\u043C\u043F\u043E\u0440\u0442\u0438\u0440\u043E\u0432\u0430\u0442\u044C \u0432 \u0442\u0435\u043A\u0443\u0449\u0438\u0439 \u043A\u0430\u0434\u0440","dmi.importFailed":"\u041D\u0435 \u0443\u0434\u0430\u043B\u043E\u0441\u044C \u043F\u0440\u043E\u0447\u0438\u0442\u0430\u0442\u044C \u0438\u0437\u043E\u0431\u0440\u0430\u0436\u0435\u043D\u0438\u0435: {error}","dmi.exportLabel":"\u042D\u043A\u0441\u043F\u043E\u0440\u0442 PNG","dmi.exportedPng":"PNG \u0441\u043E\u0445\u0440\u0430\u043D\u0451\u043D \u0432 {file}","dmi.exportFailed":"\u041E\u0448\u0438\u0431\u043A\u0430 \u044D\u043A\u0441\u043F\u043E\u0440\u0442\u0430 PNG: {error}","dmm.panelTitle":"\u041A\u0430\u0440\u0442\u0430: {name}","dmm.openLabel":"\u041F\u0440\u043E\u0441\u043C\u043E\u0442\u0440\u0435\u0442\u044C \u043A\u0430\u0440\u0442\u0443 DMM","dmm.noDef":"DMRun: \u043E\u043F\u0440\u0435\u0434\u0435\u043B\u0435\u043D\u0438\u0435 \u0434\u043B\u044F {path} \u043D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D\u043E","web.dmi.loading":"\u0417\u0430\u0433\u0440\u0443\u0437\u043A\u0430 DMI...","web.dmi.copySnippet":"\u041A\u043E\u0434 DM","web.dmi.copySnippetTip":"\u0421\u043A\u043E\u043F\u0438\u0440\u043E\u0432\u0430\u0442\u044C \u0444\u0440\u0430\u0433\u043C\u0435\u043D\u0442 icon \u0438 icon_state","web.dmi.importPng":"\u0418\u043C\u043F\u043E\u0440\u0442 PNG","web.dmi.importPngTip":"\u0418\u043C\u043F\u043E\u0440\u0442\u0438\u0440\u043E\u0432\u0430\u0442\u044C PNG \u0432 \u0442\u0435\u043A\u0443\u0449\u0438\u0439 \u043A\u0430\u0434\u0440","web.dmi.exportPng":"\u042D\u043A\u0441\u043F\u043E\u0440\u0442 PNG","web.dmi.exportPngTip":"\u042D\u043A\u0441\u043F\u043E\u0440\u0442\u0438\u0440\u043E\u0432\u0430\u0442\u044C \u0442\u0435\u043A\u0443\u0449\u0438\u0439 \u043A\u0430\u0434\u0440 \u0432 PNG","web.dmi.saveReload":"\u0421\u043E\u0445\u0440\u0430\u043D\u0438\u0442\u044C \u0438 \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u0438\u0442\u044C","web.dmi.saveReloadTip":"\u0421\u043E\u0445\u0440\u0430\u043D\u0438\u0442\u044C DMI \u0438 \u0432\u044B\u043F\u043E\u043B\u043D\u0438\u0442\u044C \u0433\u043E\u0440\u044F\u0447\u0443\u044E \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0443 \u0441\u0435\u0440\u0432\u0435\u0440\u0430","web.dmi.filterPlaceholder":"\u041F\u043E\u0438\u0441\u043A icon_state...","web.dmi.addState":"+ \u0421\u043E\u0441\u0442\u043E\u044F\u043D\u0438\u0435","web.dmi.dupState":"\u0414\u0443\u0431\u043B.","web.dmi.delState":"\u0423\u0434\u0430\u043B.","web.dmi.moveUp":"\u041F\u0435\u0440\u0435\u043C\u0435\u0441\u0442\u0438\u0442\u044C \u0432\u044B\u0448\u0435","web.dmi.moveDown":"\u041F\u0435\u0440\u0435\u043C\u0435\u0441\u0442\u0438\u0442\u044C \u043D\u0438\u0436\u0435","web.dmi.pencil":"\u041A\u0438\u0441\u0442\u044C","web.dmi.eraser":"\u041B\u0430\u0441\u0442\u0438\u043A","web.dmi.fill":"\u0417\u0430\u043B\u0438\u0432\u043A\u0430","web.dmi.dropper":"\u041F\u0438\u043F\u0435\u0442\u043A\u0430","web.dmi.line":"\u041B\u0438\u043D\u0438\u044F","web.dmi.rect":"\u041F\u0440\u044F\u043C\u043E\u0443\u0433.","web.dmi.undo":"\u041E\u0442\u043C\u0435\u043D\u0438\u0442\u044C","web.dmi.redo":"\u041F\u043E\u0432\u0442\u043E\u0440\u0438\u0442\u044C","web.dmi.mirrorX":"\u0417\u0435\u0440\u043A. X","web.dmi.mirrorY":"\u0417\u0435\u0440\u043A. Y","web.dmi.grid":"\u0421\u0435\u0442\u043A\u0430","web.dmi.onion":"\u041A\u0430\u043B\u044C\u043A\u0430","web.dmi.flipH":"\u041E\u0442\u0440\u0430\u0437. \u0413","web.dmi.flipV":"\u041E\u0442\u0440\u0430\u0437. \u0412","web.dmi.rotCW":"\u041F\u043E\u0432\u043E\u0440. 90\xB0","web.dmi.clear":"\u041E\u0447\u0438\u0441\u0442\u0438\u0442\u044C","web.dmi.zoom":"\u041C\u0430\u0441\u0448\u0442\u0430\u0431","web.dmi.ready":"\u0413\u043E\u0442\u043E\u0432\u043E (Rust-\u043A\u043E\u0434\u0435\u043A DMI \u0431\u0435\u0437 \u043F\u043E\u0442\u0435\u0440\u044C DMRun)","web.dmi.unsaved":"\u0415\u0441\u0442\u044C \u043D\u0435\u0441\u043E\u0445\u0440\u0430\u043D\u0451\u043D\u043D\u044B\u0435 \u0438\u0437\u043C\u0435\u043D\u0435\u043D\u0438\u044F (Ctrl+S)","web.dmi.savingReload":"\u0421\u043E\u0445\u0440\u0430\u043D\u0435\u043D\u0438\u0435 \u0438 \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0430...","web.dmi.loaded":"\u0417\u0430\u0433\u0440\u0443\u0436\u0435\u043D\u043E ({bytes} \u0411)","web.dmi.saved":"\u0421\u043E\u0445\u0440\u0430\u043D\u0435\u043D\u043E ({bytes} \u0411, \u0441\u043E\u0441\u0442\u043E\u044F\u043D\u0438\u0439: {count})","web.dmi.animPreview":"\u0410\u043D\u0438\u043C\u0430\u0446\u0438\u044F","web.dmi.pause":"\u041F\u0430\u0443\u0437\u0430","web.dmi.play":"\u0418\u0433\u0440\u0430\u0442\u044C","web.dmi.frameLabel":"\u041A\u0430\u0434\u0440 {cur}/{total}","web.dmi.dirLabel":"\u041D\u0430\u043F\u0440.: {label} ({byond})","web.dmi.direction":"\u041D\u0430\u043F\u0440\u0430\u0432\u043B\u0435\u043D\u0438\u0435","web.dmi.dir1":"1 \u043D\u0430\u043F\u0440.","web.dmi.dir4":"4 \u043D\u0430\u043F\u0440.","web.dmi.dir8":"8 \u043D\u0430\u043F\u0440.","web.dmi.stateProps":"\u0421\u0432\u043E\u0439\u0441\u0442\u0432\u0430 \u0441\u043E\u0441\u0442\u043E\u044F\u043D\u0438\u044F","web.dmi.name":"\u0418\u043C\u044F","web.dmi.loop":"\u0426\u0438\u043A\u043B","web.dmi.hotspot":"\u0422\u043E\u0447\u043A\u0430","web.dmi.rewind":"\u041E\u0431\u0440\u0430\u0442\u043D\u043E","web.dmi.movement":"\u0414\u0432\u0438\u0436\u0435\u043D\u0438\u0435","web.dmi.addFrame":"+ \u041A\u0430\u0434\u0440","web.dmi.dupFrame":"\u0414\u0443\u0431\u043B. \u043A\u0430\u0434\u0440","web.dmi.delFrame":"\u0423\u0434\u0430\u043B. \u043A\u0430\u0434\u0440","web.dmi.colorPalette":"\u0426\u0432\u0435\u0442 \u0438 \u043F\u0430\u043B\u0438\u0442\u0440\u0430","web.dmi.sheetColors":"\u0426\u0432\u0435\u0442\u0430 \u043B\u0438\u0441\u0442\u0430","web.dmi.stateCount":"\u0421\u043E\u0441\u0442\u043E\u044F\u043D\u0438\u0439: {count}","web.dmi.sheetDims":"{w}\xD7{h} (\u043B\u0438\u0441\u0442 {sw}\xD7{sh})","web.dmi.defaultEmptyState":"(\u043F\u0443\u0441\u0442\u043E\u0435 \u043F\u043E \u0443\u043C\u043E\u043B\u0447\u0430\u043D\u0438\u044E)","web.dmi.delayTip":"\u0417\u0430\u0434\u0435\u0440\u0436\u043A\u0430 \u043A\u0430\u0434\u0440\u0430 \u0432 \u0434\u0435\u0446\u0438\u0441\u0435\u043A\u0443\u043D\u0434\u0430\u0445 (1 = 100 \u043C\u0441)","web.dmi.dirS":"\u042E","web.dmi.dirN":"\u0421","web.dmi.dirE":"\u0412","web.dmi.dirW":"\u0417","web.dmi.dirSE":"\u042E\u0412","web.dmi.dirSW":"\u042E\u0417","web.dmi.dirNE":"\u0421\u0412","web.dmi.dirNW":"\u0421\u0417","web.dmm.loading":"\u0417\u0430\u0433\u0440\u0443\u0437\u043A\u0430 \u043A\u0430\u0440\u0442\u044B \u0438 \u0441\u043F\u0440\u0430\u0439\u0442\u043E\u0432...","web.dmm.openRaw":"\u041E\u0442\u043A\u0440\u044B\u0442\u044C \u043A\u043E\u0434 .dmm","web.dmm.zoom":"\u041C\u0430\u0441\u0448\u0442\u0430\u0431","web.dmm.fit":"\u0412\u043C\u0435\u0441\u0442\u0438\u0442\u044C","web.dmm.reset1x":"100%","web.dmm.panMode":"\u0420\u0443\u043A\u0430","web.dmm.panHint":"\u041A\u043E\u043B\u0435\u0441\u043E: \u043C\u0430\u0441\u0448\u0442\u0430\u0431 \xB7 \u041F\u041A\u041C/\u0421\u041A\u041C \u0438\u043B\u0438 Space+\u043F\u0435\u0440\u0435\u0442\u0430\u0441\u043A\u0438\u0432\u0430\u043D\u0438\u0435: \u043F\u0430\u043D\u043E\u0440\u0430\u043C\u0430 \xB7 \u041B\u041A\u041C: \u0438\u043D\u0441\u043F\u0435\u043A\u0442\u043E\u0440","web.dmm.layerArea":"\u041E\u0431\u043B\u0430\u0441\u0442\u0438","web.dmm.layerTurf":"\u041F\u043E\u043B\u044B/\u0441\u0442\u0435\u043D\u044B","web.dmm.layerObj":"\u041E\u0431\u044A\u0435\u043A\u0442\u044B","web.dmm.layerMob":"\u041C\u043E\u0431\u044B","web.dmm.layerHelper":"\u0425\u0435\u043B\u043F\u0435\u0440\u044B","web.dmm.layerGrid":"\u0421\u0435\u0442\u043A\u0430","web.dmm.minimap":"\u041C\u0438\u043D\u0438\u043A\u0430\u0440\u0442\u0430","web.dmm.spritesProgress":"\u0421\u043F\u0440\u0430\u0439\u0442\u044B: {loaded}/{total}","web.dmm.spritesReady":"DMI \u0437\u0430\u0433\u0440\u0443\u0436\u0435\u043D\u043E: {total}","web.dmm.noDme":".dme \u043D\u0435 \u043F\u0440\u043E\u0438\u043D\u0434\u0435\u043A\u0441\u0438\u0440\u043E\u0432\u0430\u043D (\u0446\u0432\u0435\u0442\u043E\u0432\u043E\u0439 \u0440\u0435\u0436\u0438\u043C)","web.dmm.openDmi":"\u0420\u0435\u0434. DMI","web.dmm.searchTitle":"\u041F\u043E\u0438\u0441\u043A \u043F\u0440\u0435\u0444\u0430\u0431\u043E\u0432 \u043D\u0430 \u043A\u0430\u0440\u0442\u0435","web.dmm.searchBtn":"\u041D\u0430\u0439\u0442\u0438","web.dmm.clearSearch":"\u0421\u0431\u0440\u043E\u0441","web.dmm.legend":"\u041B\u0435\u0433\u0435\u043D\u0434\u0430","web.dmm.clickHint":"\u041D\u0430\u0436\u043C\u0438\u0442\u0435 \u043D\u0430 \u043B\u044E\u0431\u043E\u0439 \u0442\u0430\u0439\u043B \u043A\u0430\u0440\u0442\u044B, \u0447\u0442\u043E\u0431\u044B \u0443\u0432\u0438\u0434\u0435\u0442\u044C \u0435\u0433\u043E \u0441\u043F\u0440\u0430\u0439\u0442\u044B, \u0441\u0442\u0435\u043A \u043F\u0440\u0435\u0444\u0430\u0431\u043E\u0432 \u0438 \u043F\u0435\u0440\u0435\u043E\u043F\u0440\u0435\u0434\u0435\u043B\u0435\u043D\u0438\u044F \u043F\u0435\u0440\u0435\u043C\u0435\u043D\u043D\u044B\u0445.","web.dmm.counts":"turf: {turfs} \xB7 obj: {objs} \xB7 mob: {mobs}","web.dmm.tileHeader":"\u0422\u0430\u0439\u043B ({x}, {y}, {z}) \xB7 \u043A\u043B\u044E\u0447={key}","web.dmm.gotoTip":"\u041D\u0430\u0436\u043C\u0438\u0442\u0435 \u0434\u043B\u044F \u043F\u0435\u0440\u0435\u0445\u043E\u0434\u0430 \u043A \u043E\u043F\u0440\u0435\u0434\u0435\u043B\u0435\u043D\u0438\u044E DM","web.dmm.searchHeader":"\u041F\u043E\u0438\u0441\u043A '{query}': \u0441\u043E\u0432\u043F\u0430\u0434\u0435\u043D\u0438\u0439 {count}","web.dmm.errorPrefix":"\u041E\u0448\u0438\u0431\u043A\u0430: ","toolchain.downloadBtn":"\u0421\u043A\u0430\u0447\u0430\u0442\u044C \u0438\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u044B","toolchain.selectBtn":"\u0423\u043A\u0430\u0437\u0430\u0442\u044C \u0444\u0430\u0439\u043B...","toolchain.downloading":"\u0417\u0430\u0433\u0440\u0443\u0437\u043A\u0430 \u0438\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u043E\u0432 DMRun ({platform})...","toolchain.downloaded":"\u0418\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u044B DMRun \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D\u044B \u0432 {dir}. \u041F\u0435\u0440\u0435\u0437\u0430\u043F\u0443\u0441\u043A \u044F\u0437\u044B\u043A\u043E\u0432\u043E\u0433\u043E \u0441\u0435\u0440\u0432\u0435\u0440\u0430...","toolchain.downloadFailed":"\u041E\u0448\u0438\u0431\u043A\u0430 \u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0438 \u0438\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u043E\u0432 DMRun: {error}","toolchain.unsupported":"\u0414\u043B\u044F {platform} \u043D\u0435\u0442 \u043F\u0440\u0435\u0434\u0441\u043E\u0431\u0440\u0430\u043D\u043D\u044B\u0445 \u0431\u0438\u043D\u0430\u0440\u043D\u0438\u043A\u043E\u0432 DMRun. \u0421\u043E\u0431\u0435\u0440\u0438\u0442\u0435 `cargo build --release -p dmrun-lsp` \u0438\u043B\u0438 \u0437\u0430\u0434\u0430\u0439\u0442\u0435 `dmrun.lspPath`.","dme.selectPlaceholder":"\u0412\u044B\u0431\u0435\u0440\u0438\u0442\u0435 \u043E\u0441\u043D\u043E\u0432\u043D\u043E\u0439 .dme \u043F\u0440\u043E\u0435\u043A\u0442 \u0434\u043B\u044F LSP, \u0437\u0430\u043F\u0443\u0441\u043A\u0430 \u0438 \u043E\u0442\u043B\u0430\u0434\u043A\u0438","panel.noDme":".dme \u043D\u0435 \u043D\u0430\u0439\u0434\u0435\u043D","panel.none":"\u041D\u0435\u0442","panel.autoTag":"\u0430\u0432\u0442\u043E","panel.lspRunning":"\u0420\u0430\u0431\u043E\u0442\u0430\u0435\u0442","panel.lspStarting":"\u0417\u0430\u043F\u0443\u0441\u043A...","panel.lspStopped":"\u041E\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D","panel.lspMissing":"\u041D\u0435 \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D","panel.secActions":"\u0411\u044B\u0441\u0442\u0440\u044B\u0435 \u0434\u0435\u0439\u0441\u0442\u0432\u0438\u044F","panel.actRunWorld":"\u0417\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u044C \u043C\u0438\u0440 (Hot Reload)","panel.actRunWorldTip":"\u0417\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u044C \u0441\u0435\u0440\u0432\u0435\u0440 DMRun \u0441 --lenient --hot-reload \u0438 \u043E\u0442\u043A\u0440\u044B\u0442\u044C \u0432\u0435\u0431-\u043A\u043B\u0438\u0435\u043D\u0442 \u0432 \u0431\u0440\u0430\u0443\u0437\u0435\u0440\u0435","panel.actOpenWebClient":"\u041E\u0442\u043A\u0440\u044B\u0442\u044C \u0432\u0435\u0431-\u043A\u043B\u0438\u0435\u043D\u0442","panel.actOpenWebClientTip":"\u041E\u0442\u043A\u0440\u044B\u0442\u044C \u0437\u0430\u043F\u0443\u0449\u0435\u043D\u043D\u044B\u0439 \u043C\u0438\u0440 \u0432 \u0431\u0440\u0430\u0443\u0437\u0435\u0440\u0435 (\u0432\u043D\u0435\u0448\u043D\u0438\u0439 \u0431\u0440\u0430\u0443\u0437\u0435\u0440 \u0440\u0435\u043A\u043E\u043C\u0435\u043D\u0434\u0443\u0435\u0442\u0441\u044F \u0434\u043B\u044F WebGPU/WebGL2)","panel.browserExternal":"\u0411\u0440\u0430\u0443\u0437\u0435\u0440","panel.browserBuiltin":"VS Code","panel.actDebugWorld":"\u041E\u0442\u043B\u0430\u0434\u043A\u0430 \u043C\u0438\u0440\u0430 (F5)","panel.actDebugWorldTip":"\u0417\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u044C \u043E\u0442\u043B\u0430\u0434\u0447\u0438\u043A DMRun DAP \u0441 \u0442\u043E\u0447\u043A\u0430\u043C\u0438 \u043E\u0441\u0442\u0430\u043D\u043E\u0432\u0430","panel.actHotReload":"\u0413\u043E\u0440\u044F\u0447\u0430\u044F \u043F\u0435\u0440\u0435\u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0430","panel.actOpenStudio":"\u041E\u0442\u043A\u0440\u044B\u0442\u044C DMRun Studio","panel.actPreviewDmm":"\u041F\u0440\u043E\u0441\u043C\u043E\u0442\u0440 \u043A\u0430\u0440\u0442\u044B DMM","panel.actPreviewDmmTip":"\u041E\u0442\u043A\u0440\u044B\u0442\u044C \u0438\u043D\u0442\u0435\u0440\u0430\u043A\u0442\u0438\u0432\u043D\u044B\u0439 \u043F\u0440\u043E\u0441\u043C\u043E\u0442\u0440\u0449\u0438\u043A \u043A\u0430\u0440\u0442 DMM \u0441\u043E \u0441\u043F\u0440\u0430\u0439\u0442\u0430\u043C\u0438","panel.actCreateDmi":"\u041D\u043E\u0432\u044B\u0439 \u0441\u043F\u0440\u0430\u0439\u0442-\u043B\u0438\u0441\u0442 DMI","panel.actCreateDmiTip":"\u0421\u043E\u0437\u0434\u0430\u0442\u044C \u043D\u043E\u0432\u044B\u0439 \u0444\u0430\u0439\u043B .dmi \u0438 \u043E\u0442\u043A\u0440\u044B\u0442\u044C \u0440\u0435\u0434\u0430\u043A\u0442\u043E\u0440 \u043F\u0438\u043A\u0441\u0435\u043B\u0435\u0439","panel.secEnv":"\u041F\u0440\u043E\u0435\u043A\u0442 \u0438 \u0438\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u044B","panel.envDme":"\u0410\u043A\u0442\u0438\u0432\u043D\u044B\u0439 .dme","panel.envDefines":"\u041C\u0430\u043A\u0440\u043E\u0441\u044B (-D)","panel.envDefinesTip":"\u041C\u0430\u043A\u0440\u043E\u0441\u044B \u043F\u0440\u0435\u043F\u0440\u043E\u0446\u0435\u0441\u0441\u043E\u0440\u0430 (\u0434\u043B\u044F SS13/TG \u0430\u0432\u0442\u043E\u043C\u0430\u0442\u0438\u0447\u0435\u0441\u043A\u0438 \u0434\u043E\u0431\u0430\u0432\u043B\u044F\u0435\u0442\u0441\u044F -D CBT). \u041D\u0430\u0436\u043C\u0438\u0442\u0435 \u0434\u043B\u044F \u043D\u0430\u0441\u0442\u0440\u043E\u0439\u043A\u0438.","panel.envLsp":"\u042F\u0437\u044B\u043A\u043E\u0432\u043E\u0439 \u0441\u0435\u0440\u0432\u0435\u0440","panel.envLspRestartTip":"\u041D\u0430\u0436\u043C\u0438\u0442\u0435 \u0434\u043B\u044F \u043F\u0435\u0440\u0435\u0437\u0430\u043F\u0443\u0441\u043A\u0430 dmrun-lsp","panel.envLspDownloadTip":"\u041D\u0430\u0436\u043C\u0438\u0442\u0435 \u0434\u043B\u044F \u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0438 \u0438\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u043E\u0432 DMRun","panel.actRestartLsp":"\u041F\u0435\u0440\u0435\u0437\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u044C \u044F\u0437\u044B\u043A\u043E\u0432\u043E\u0439 \u0441\u0435\u0440\u0432\u0435\u0440","panel.actDownloadToolchain":"\u0421\u043A\u0430\u0447\u0430\u0442\u044C / \u043E\u0431\u043D\u043E\u0432\u0438\u0442\u044C \u0438\u043D\u0441\u0442\u0440\u0443\u043C\u0435\u043D\u0442\u044B","panel.actSettings":"\u041D\u0430\u0441\u0442\u0440\u043E\u0439\u043A\u0438 DMRun","panel.envWorldPort":"\u041F\u043E\u0440\u0442 \u043C\u0438\u0440\u0430","panel.envStudioPort":"\u041F\u043E\u0440\u0442 Studio","panel.envPortTip":"\u041D\u0430\u0436\u043C\u0438\u0442\u0435, \u0447\u0442\u043E\u0431\u044B \u0438\u0437\u043C\u0435\u043D\u0438\u0442\u044C \u043F\u043E\u0440\u0442 (\u043D\u0430\u043F\u0440\u0438\u043C\u0435\u0440 8888) \u0438\u043B\u0438 \u043F\u043E\u043B\u043D\u044B\u0439 URL","panel.envRuntime":"\u0421\u0435\u0440\u0432\u0435\u0440\u043D\u0430\u044F \u0441\u0440\u0435\u0434\u0430 (dmrun)","panel.runtimeReady":"\u0413\u043E\u0442\u043E\u0432\u043E","panel.envRuntimeReadyTip":"\u0418\u0441\u043F\u043E\u043B\u043D\u044F\u0435\u043C\u044B\u0439 \u0444\u0430\u0439\u043B dmrun \u043D\u0430\u0439\u0434\u0435\u043D \u2014 \u043D\u0430\u0436\u043C\u0438\u0442\u0435 \u0434\u043B\u044F \u043D\u0430\u0441\u0442\u0440\u043E\u0439\u043A\u0438","panel.envRuntimeDownloadTip":"\u041D\u0430\u0436\u043C\u0438\u0442\u0435, \u0447\u0442\u043E\u0431\u044B \u0441\u043A\u0430\u0447\u0430\u0442\u044C \u0433\u043E\u0442\u043E\u0432\u0443\u044E \u0441\u0440\u0435\u0434\u0443 DMRun (\u0431\u0435\u0437 \u043A\u043B\u043E\u043D\u0438\u0440\u043E\u0432\u0430\u043D\u0438\u044F \u0440\u0435\u043F\u043E\u0437\u0438\u0442\u043E\u0440\u0438\u044F)","panel.actDownloadRuntime":"\u0421\u043A\u0430\u0447\u0430\u0442\u044C / \u043E\u0431\u043D\u043E\u0432\u0438\u0442\u044C \u0441\u0435\u0440\u0432\u0435\u0440 DMRun","port.worldTitle":"\u041D\u0430\u0441\u0442\u0440\u043E\u0438\u0442\u044C \u043F\u043E\u0440\u0442 / URL \u0441\u0435\u0440\u0432\u0435\u0440\u0430 \u043C\u0438\u0440\u0430 DMRun","port.studioTitle":"\u041D\u0430\u0441\u0442\u0440\u043E\u0438\u0442\u044C \u043F\u043E\u0440\u0442 / URL DMRun Studio","port.prompt":"\u0412\u0432\u0435\u0434\u0438\u0442\u0435 \u043D\u043E\u043C\u0435\u0440 \u043F\u043E\u0440\u0442\u0430 (\u043D\u0430\u043F\u0440\u0438\u043C\u0435\u0440 8888) \u0438\u043B\u0438 \u043F\u043E\u043B\u043D\u044B\u0439 URL (\u0441\u0435\u0439\u0447\u0430\u0441: {current})","port.invalid":"\u041D\u0435\u043A\u043E\u0440\u0440\u0435\u043A\u0442\u043D\u044B\u0439 \u043F\u043E\u0440\u0442 \u0438\u043B\u0438 URL. \u0412\u0432\u0435\u0434\u0438\u0442\u0435 \u043F\u043E\u0440\u0442 (1\u201365535) \u0438\u043B\u0438 http(s):// URL.","port.updated":"\u0410\u0434\u0440\u0435\u0441 DMRun \u043E\u0431\u043D\u043E\u0432\u043B\u0451\u043D: {url}.","runtime.downloadBtn":"\u0421\u043A\u0430\u0447\u0430\u0442\u044C \u0441\u0440\u0435\u0434\u0443 DMRun","runtime.downloading":"\u0417\u0430\u0433\u0440\u0443\u0437\u043A\u0430 \u0441\u0435\u0440\u0432\u0435\u0440\u043D\u043E\u0439 \u0441\u0440\u0435\u0434\u044B DMRun ({platform})...","runtime.downloaded":"\u0421\u0435\u0440\u0432\u0435\u0440\u043D\u0430\u044F \u0441\u0440\u0435\u0434\u0430 DMRun \u0443\u0441\u0442\u0430\u043D\u043E\u0432\u043B\u0435\u043D\u0430 \u0432 {file}.","runtime.downloadFailed":"\u041E\u0448\u0438\u0431\u043A\u0430 \u0437\u0430\u0433\u0440\u0443\u0437\u043A\u0438 DMRun: {error}","runtime.unsupported":"\u0414\u043B\u044F {platform} \u043D\u0435\u0442 \u043F\u0440\u0435\u0434\u0441\u043E\u0431\u0440\u0430\u043D\u043D\u043E\u0439 \u0441\u0440\u0435\u0434\u044B DMRun. \u0417\u0430\u0434\u0430\u0439\u0442\u0435 `dmrun.binPath`.","webClient.waiting":"\u0417\u0430\u043F\u0443\u0441\u043A {label} \u2014 {url} \u043E\u0442\u043A\u0440\u043E\u0435\u0442\u0441\u044F \u043F\u043E\u0441\u043B\u0435 \u0433\u043E\u0442\u043E\u0432\u043D\u043E\u0441\u0442\u0438...","webClient.notResponding":"\u0421\u0435\u0440\u0432\u0435\u0440 \u043C\u0438\u0440\u0430 DMRun \u043D\u0435 \u043E\u0442\u0432\u0435\u0447\u0430\u0435\u0442 \u043F\u043E \u0430\u0434\u0440\u0435\u0441\u0443 {url}.","webClient.launchBtn":"\u0417\u0430\u043F\u0443\u0441\u0442\u0438\u0442\u044C \u043C\u0438\u0440","webClient.openAnywayBtn":"\u0412\u0441\u0451 \u0440\u0430\u0432\u043D\u043E \u043E\u0442\u043A\u0440\u044B\u0442\u044C"},MESSAGES_ES={"status.title":"DMRun Studio","status.tooltip":`Clic para abrir DMRun Studio ({studioUrl})
LSP: {lspSummary}
Recarga en caliente: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: No se encontr\xF3 'dmrun-lsp'. Comp\xEDlelo (`cargo build --release -p dmrun-lsp`) o configure `dmrun.lspPath`.","lsp.notFoundShort":"dmrun-lsp no encontrado","lsp.started":"DMRun: Servidor de lenguaje iniciado ({name} {version}).","lsp.startFailed":"DMRun: Error al iniciar dmrun-lsp: {error}","dap.notFound":"DMRun: No se encontr\xF3 'dmrun-dap'. Comp\xEDlelo con `cargo build --release -p dmrun-lsp` o configure `dmrun.dapPath`.","bin.notFound":"DMRun: No se encontr\xF3 'dmrun'. Comp\xEDlelo con `cargo build --release -p dmrun` o configure `dmrun.binPath`.","studio.notResponding":"DMRun Studio no responde en {url}.","studio.launchBtn":"Iniciar dmrun studio en terminal","studio.openAnywayBtn":"Abrir URL de todos modos","studio.starting":"Iniciando DMRun Studio en la terminal \u2014 abra {url} cuando est\xE9 listo.","reload.forbidden":"Recarga en caliente denegada (HTTP 403). Verifique `dmrun.adminToken` (DMRUN_ADMIN_TOKEN).","reload.unavailable":"Recarga en caliente no disponible (HTTP 404). Inicie el servidor con `--hot-reload`.","reload.httpFailed":"Error de recarga en caliente (HTTP {status}): {body}","reload.failed":"Error de recarga en caliente ({ms}): {error}","reload.success":"Recarga en caliente completada: {summary} en {ms}{suffix}","reload.rebootSuffix":" ({count} cambio(s) estructural(es) requieren reinicio)","reload.unreachable":"No se pudo conectar a {endpoint}: {error}","reload.procs":"{count} proc(s)","reload.assets":"{count} recurso(s)","reload.skin":"interfaz","run.noDme":"DMRun: No se encontr\xF3 ning\xFAn archivo .dme en el espacio de trabajo.","run.pickDme":"Seleccione un mundo .dme para ejecutar con DMRun (--lenient --hot-reload)","tree.globalProcs":"Procs globales","tree.globalVars":"Variables globales","tree.macros":"Macros (#define)","tree.dmiGroup":"Hojas de sprites DMI (.dmi)","tree.dmmGroup":"Mapas DMM (.dmm)","tree.builtinsMsg":"\xC1rbol de Objetos DM: tipos y miembros integrados {state}.","tree.inheritedMsg":"\xC1rbol de Objetos DM: miembros heredados {state}.","tree.shown":"mostrados","tree.hidden":"ocultos","tree.filterTitle":"Filtrar \xC1rbol de Objetos DM","tree.filterPrompt":"Ingrese subcadena de ruta de tipo (vac\xEDo para limpiar)","tree.notInType":"El cursor no est\xE1 dentro de una definici\xF3n de tipo DM.","tree.assetsFilterTitle":"Filtrar recursos (.dmi / .dmm)","tree.assetsFilterPrompt":"Ingrese subcadena de nombre de archivo (vac\xEDo para limpiar)","tree.gotoDef":"Ir a definici\xF3n","tree.openDmiEditor":"Abrir en Editor DMI DMRun","tree.previewDmm":"Previsualizar mapa DMM","dmi.createLabel":"Crear DMI","dmi.pickDims":"Seleccione dimensiones de celda DMI","dmi.dim32Desc":"Tile / objeto est\xE1ndar de SS13","dmi.dim64Desc":"Sprite grande / veh\xEDculo / jefe","dmi.dim16Desc":"HUD peque\xF1o / mini icono","dmi.dim48Desc":"Mob alto / maquinaria mediana","dmi.dimCustomLabel":"Personalizado...","dmi.dimCustomDesc":"Introducir ancho\xD7alto manualmente","dmi.dimCustomTitle":"Dimensiones DMI personalizadas","dmi.dimCustomPrompt":"Introduzca ANCHOxALTO (ej. 32x64)","dmi.dimInvalid":"Formato inv\xE1lido. Use ANCHOxALTO (ej. 32x32).","dmi.stateTitle":"Nombre inicial de icon_state","dmi.statePrompt":"D\xE9jelo vac\xEDo para el estado predeterminado","dmi.pickDirs":"Seleccione n\xFAmero de direcciones","dmi.dir1Desc":"1 direcci\xF3n (Sur)","dmi.dir4Desc":"4 direcciones cardinales (S, N, E, O)","dmi.dir8Desc":"8 direcciones (incluye diagonales)","dmi.createFailed":"Error al crear DMI: {error}","dmi.copiedSnippet":'Fragmento DM copiado para "{target}"',"dmi.saveReloadFailed":"Error al guardar y recargar DMI: {error}","dmi.importLabel":"Importar al fotograma actual","dmi.importFailed":"Error al leer imagen: {error}","dmi.exportLabel":"Exportar PNG","dmi.exportedPng":"PNG exportado a {file}","dmi.exportFailed":"Error al exportar PNG: {error}","dmm.panelTitle":"Mapa: {name}","dmm.openLabel":"Previsualizar mapa DMM","dmm.noDef":"DMRun: No se encontr\xF3 definici\xF3n para {path}","web.dmi.loading":"Cargando DMI...","web.dmi.copySnippet":"Copiar DM","web.dmi.copySnippetTip":"Copiar fragmento DM de icon e icon_state","web.dmi.importPng":"Importar PNG","web.dmi.importPngTip":"Importar PNG al fotograma activo","web.dmi.exportPng":"Exportar PNG","web.dmi.exportPngTip":"Exportar fotograma activo como PNG","web.dmi.saveReload":"Guardar y Recargar","web.dmi.saveReloadTip":"Guardar DMI y recargar servidor DMRun","web.dmi.filterPlaceholder":"Filtrar icon_state...","web.dmi.addState":"+ Estado","web.dmi.dupState":"Dup","web.dmi.delState":"Elim","web.dmi.moveUp":"Subir estado","web.dmi.moveDown":"Bajar estado","web.dmi.pencil":"L\xE1piz","web.dmi.eraser":"Borrador","web.dmi.fill":"Relleno","web.dmi.dropper":"Gotero","web.dmi.line":"L\xEDnea","web.dmi.rect":"Rect","web.dmi.undo":"Deshacer","web.dmi.redo":"Rehacer","web.dmi.mirrorX":"Espejo X","web.dmi.mirrorY":"Espejo Y","web.dmi.grid":"Rejilla","web.dmi.onion":"Cebolla","web.dmi.flipH":"Voltear H","web.dmi.flipV":"Voltear V","web.dmi.rotCW":"Girar 90\xB0","web.dmi.clear":"Limpiar","web.dmi.zoom":"Zoom","web.dmi.ready":"Listo (c\xF3dec Rust DMI sin p\xE9rdidas de DMRun)","web.dmi.unsaved":"Cambios sin guardar (Ctrl+S para guardar)","web.dmi.savingReload":"Guardando y recargando...","web.dmi.loaded":"Cargado ({bytes} B)","web.dmi.saved":"Guardado ({bytes} B, {count} estado(s))","web.dmi.animPreview":"Vista previa animada","web.dmi.pause":"Pausa","web.dmi.play":"Reproducir","web.dmi.frameLabel":"Fotograma {cur}/{total}","web.dmi.dirLabel":"Dir: {label} ({byond})","web.dmi.direction":"Direcci\xF3n","web.dmi.dir1":"1 dir","web.dmi.dir4":"4 dirs","web.dmi.dir8":"8 dirs","web.dmi.stateProps":"Propiedades del estado","web.dmi.name":"Nombre","web.dmi.loop":"Bucle","web.dmi.hotspot":"Punto","web.dmi.rewind":"Rebobinar","web.dmi.movement":"Movimiento","web.dmi.addFrame":"+ Fotog.","web.dmi.dupFrame":"Dup fotog.","web.dmi.delFrame":"Elim fotog.","web.dmi.colorPalette":"Color y Paleta","web.dmi.sheetColors":"Colores de la hoja","web.dmi.stateCount":"{count} estado(s)","web.dmi.sheetDims":"{w}\xD7{h} (hoja {sw}\xD7{sh})","web.dmi.defaultEmptyState":"(estado vac\xEDo predeterminado)","web.dmi.delayTip":"Retardo en d\xE9cimas de segundo (1 = 100ms)","web.dmi.dirS":"S","web.dmi.dirN":"N","web.dmi.dirE":"E","web.dmi.dirW":"O","web.dmi.dirSE":"SE","web.dmi.dirSW":"SO","web.dmi.dirNE":"NE","web.dmi.dirNW":"NO","web.dmm.loading":"Cargando mapa y sprites...","web.dmm.openRaw":"Abrir .dmm texto","web.dmm.zoom":"Zoom","web.dmm.fit":"Ajustar","web.dmm.reset1x":"100%","web.dmm.panMode":"Mover","web.dmm.panHint":"Rueda: zoom \xB7 Arrastrar der./medio o Espacio+arrastrar: mover \xB7 Clic: inspeccionar","web.dmm.layerArea":"\xC1reas","web.dmm.layerTurf":"Turfs","web.dmm.layerObj":"Objetos","web.dmm.layerMob":"Mobs","web.dmm.layerHelper":"Ayudantes","web.dmm.layerGrid":"Rejilla","web.dmm.minimap":"Minimapa","web.dmm.spritesProgress":"Sprites: {loaded}/{total}","web.dmm.spritesReady":"{total} DMI cargado(s)","web.dmm.noDme":"Sin .dme indexado (colores de respaldo)","web.dmm.openDmi":"Editar DMI","web.dmm.searchTitle":"Buscar prefabs en el mapa","web.dmm.searchBtn":"Buscar","web.dmm.clearSearch":"Limpiar","web.dmm.legend":"Leyenda","web.dmm.clickHint":"Haga clic en cualquier casilla del mapa para inspeccionar sus sprites, prefabs y variables.","web.dmm.counts":"{turfs} turfs \xB7 {objs} objs \xB7 {mobs} mobs","web.dmm.tileHeader":"Casilla ({x}, {y}, {z}) \xB7 clave={key}","web.dmm.gotoTip":"Clic para ir a la definici\xF3n DM","web.dmm.searchHeader":"B\xFAsqueda '{query}': {count} coincidencia(s)","web.dmm.errorPrefix":"Error: ","toolchain.downloadBtn":"Descargar herramientas","toolchain.selectBtn":"Seleccionar binario...","toolchain.downloading":"Descargando herramientas de DMRun ({platform})...","toolchain.downloaded":"Herramientas de DMRun instaladas en {dir}. Reiniciando servidor de lenguaje...","toolchain.downloadFailed":"Error al descargar herramientas de DMRun: {error}","toolchain.unsupported":"No hay binarios precompilados de DMRun para {platform}. Compile con `cargo build --release -p dmrun-lsp` o configure `dmrun.lspPath`.","dme.selectPlaceholder":"Seleccione el proyecto .dme activo para LSP, ejecuci\xF3n y depuraci\xF3n","panel.noDme":"Sin .dme","panel.none":"Ninguno","panel.autoTag":"auto","panel.lspRunning":"Activo","panel.lspStarting":"Iniciando...","panel.lspStopped":"Detenido","panel.lspMissing":"No instalado","panel.secActions":"Acciones r\xE1pidas","panel.actRunWorld":"Iniciar mundo (Recarga en caliente)","panel.actRunWorldTip":"Iniciar servidor DMRun con --lenient --hot-reload y abrir el cliente web en el navegador","panel.actOpenWebClient":"Abrir cliente web","panel.actOpenWebClientTip":"Abrir el mundo en el navegador (se recomienda navegador externo para WebGPU/WebGL2 completo)","panel.browserExternal":"Navegador","panel.browserBuiltin":"VS Code","panel.actDebugWorld":"Depurar mundo (F5)","panel.actDebugWorldTip":"Iniciar depurador DMRun DAP con puntos de interrupci\xF3n","panel.actHotReload":"Recargar servidor en caliente","panel.actOpenStudio":"Abrir DMRun Studio","panel.actPreviewDmm":"Previsualizar mapa DMM","panel.actPreviewDmmTip":"Abrir visor interactivo de mapas DMM con sprites completos","panel.actCreateDmi":"Nueva hoja DMI","panel.actCreateDmiTip":"Crear un archivo .dmi nuevo y abrir el editor de p\xEDxeles","panel.secEnv":"Proyecto y herramientas","panel.envDme":".dme activo","panel.envDefines":"Macros (-D)","panel.envDefinesTip":"Macros de preprocesador (detecta -D CBT autom\xE1ticamente en SS13/TG). Clic para configurar.","panel.envLsp":"Servidor de lenguaje","panel.envLspRestartTip":"Clic para reiniciar dmrun-lsp","panel.envLspDownloadTip":"Clic para descargar las herramientas de DMRun","panel.actRestartLsp":"Reiniciar servidor de lenguaje","panel.actDownloadToolchain":"Descargar / Actualizar herramientas","panel.actSettings":"Configuraci\xF3n de DMRun","panel.envWorldPort":"Puerto del mundo","panel.envStudioPort":"Puerto de Studio","panel.envPortTip":"Clic para cambiar el puerto (ej. 8888) o la URL completa","panel.envRuntime":"Runtime del servidor (dmrun)","panel.runtimeReady":"Listo","panel.envRuntimeReadyTip":"Binario dmrun encontrado \u2014 clic para abrir configuraci\xF3n","panel.envRuntimeDownloadTip":"Clic para descargar el runtime precompilado de DMRun (sin clonar el repositorio)","panel.actDownloadRuntime":"Descargar / Actualizar runtime DMRun","port.worldTitle":"Configurar puerto / URL del servidor de mundo","port.studioTitle":"Configurar puerto / URL de DMRun Studio","port.prompt":"Ingrese un n\xFAmero de puerto (ej. 8888) o una URL completa (actual: {current})","port.invalid":"Puerto o URL no v\xE1lidos. Ingrese un puerto (1\u201365535) o una URL http(s)://.","port.updated":"Direcci\xF3n DMRun actualizada a {url}.","runtime.downloadBtn":"Descargar runtime DMRun","runtime.downloading":"Descargando runtime DMRun ({platform})...","runtime.downloaded":"Runtime del servidor DMRun instalado en {file}.","runtime.downloadFailed":"Error al descargar runtime DMRun: {error}","runtime.unsupported":"No hay runtime precompilado de DMRun para {platform}. Configure `dmrun.binPath`.","webClient.waiting":"Iniciando {label} \u2014 se abrir\xE1 {url} al estar listo...","webClient.notResponding":"El servidor de mundo DMRun no responde en {url}.","webClient.launchBtn":"Iniciar mundo ahora","webClient.openAnywayBtn":"Abrir de todos modos"},MESSAGES_PT_BR={"status.title":"DMRun Studio","status.tooltip":`Clique para abrir o DMRun Studio ({studioUrl})
LSP: {lspSummary}
Hot Reload: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: N\xE3o foi poss\xEDvel localizar 'dmrun-lsp'. Compile (`cargo build --release -p dmrun-lsp`) ou defina `dmrun.lspPath`.","lsp.notFoundShort":"dmrun-lsp n\xE3o encontrado","lsp.started":"DMRun: Servidor de linguagem iniciado ({name} {version}).","lsp.startFailed":"DMRun: Falha ao iniciar dmrun-lsp: {error}","dap.notFound":"DMRun: N\xE3o foi poss\xEDvel localizar 'dmrun-dap'. Compile com `cargo build --release -p dmrun-lsp` ou defina `dmrun.dapPath`.","bin.notFound":"DMRun: N\xE3o foi poss\xEDvel localizar 'dmrun'. Compile com `cargo build --release -p dmrun` ou defina `dmrun.binPath`.","studio.notResponding":"DMRun Studio n\xE3o est\xE1 respondendo em {url}.","studio.launchBtn":"Iniciar dmrun studio no terminal","studio.openAnywayBtn":"Abrir URL mesmo assim","studio.starting":"Iniciando DMRun Studio no terminal \u2014 abra {url} assim que estiver pronto.","reload.forbidden":"Hot Reload negado (HTTP 403). Verifique `dmrun.adminToken` (DMRUN_ADMIN_TOKEN).","reload.unavailable":"Hot Reload indispon\xEDvel (HTTP 404). Inicie o servidor com `--hot-reload`.","reload.httpFailed":"Falha no Hot Reload (HTTP {status}): {body}","reload.failed":"Falha no Hot Reload ({ms}): {error}","reload.success":"Hot Reload conclu\xEDdo: {summary} em {ms}{suffix}","reload.rebootSuffix":" ({count} altera\xE7\xE3o(\xF5es) estrutural(is) requer(em) rein\xEDcio)","reload.unreachable":"N\xE3o foi poss\xEDvel conectar a {endpoint}: {error}","reload.procs":"{count} proc(s)","reload.assets":"{count} recurso(s)","reload.skin":"skin","run.noDme":"DMRun: Nenhum arquivo .dme encontrado no workspace atual.","run.pickDme":"Selecione um mundo .dme para executar com DMRun (--lenient --hot-reload)","tree.globalProcs":"Procs globais","tree.globalVars":"Vari\xE1veis globais","tree.macros":"Macros (#define)","tree.dmiGroup":"Planilhas DMI (.dmi)","tree.dmmGroup":"Mapas DMM (.dmm)","tree.builtinsMsg":"\xC1rvore de Objetos DM: tipos e membros nativos {state}.","tree.inheritedMsg":"\xC1rvore de Objetos DM: membros herdados {state}.","tree.shown":"exibidos","tree.hidden":"ocultos","tree.filterTitle":"Filtrar \xC1rvore de Objetos DM","tree.filterPrompt":"Digite parte do caminho do tipo (vazio para limpar)","tree.notInType":"O cursor n\xE3o est\xE1 dentro de uma defini\xE7\xE3o de tipo DM.","tree.assetsFilterTitle":"Filtrar recursos (.dmi / .dmm)","tree.assetsFilterPrompt":"Digite parte do nome do arquivo (vazio para limpar)","tree.gotoDef":"Ir para defini\xE7\xE3o","tree.openDmiEditor":"Abrir no Editor DMI DMRun","tree.previewDmm":"Visualizar mapa DMM","dmi.createLabel":"Criar DMI","dmi.pickDims":"Selecione as dimens\xF5es da c\xE9lula DMI","dmi.dim32Desc":"Tile / item padr\xE3o de SS13","dmi.dim64Desc":"Sprite grande / ve\xEDculo / chefe","dmi.dim16Desc":"HUD pequeno / mini \xEDcone","dmi.dim48Desc":"Mob alto / m\xE1quina m\xE9dia","dmi.dimCustomLabel":"Personalizado...","dmi.dimCustomDesc":"Digitar largura\xD7altura manualmente","dmi.dimCustomTitle":"Dimens\xF5es DMI personalizadas","dmi.dimCustomPrompt":"Digite LARGURAxALTURA (ex.: 32x64)","dmi.dimInvalid":"Formato inv\xE1lido. Use LARGURAxALTURA (ex.: 32x32).","dmi.stateTitle":"Nome inicial do icon_state","dmi.statePrompt":"Deixe vazio para o estado padr\xE3o","dmi.pickDirs":"Selecione o n\xFAmero de dire\xE7\xF5es","dmi.dir1Desc":"1 dire\xE7\xE3o (Sul)","dmi.dir4Desc":"4 dire\xE7\xF5es cardeais (S, N, L, O)","dmi.dir8Desc":"8 dire\xE7\xF5es (incluindo diagonais)","dmi.createFailed":"Falha ao criar DMI: {error}","dmi.copiedSnippet":'Trecho DM copiado para "{target}"',"dmi.saveReloadFailed":"Falha ao salvar e recarregar DMI: {error}","dmi.importLabel":"Importar para o quadro atual","dmi.importFailed":"Falha ao ler imagem: {error}","dmi.exportLabel":"Exportar PNG","dmi.exportedPng":"PNG exportado para {file}","dmi.exportFailed":"Falha ao exportar PNG: {error}","dmm.panelTitle":"Mapa: {name}","dmm.openLabel":"Visualizar mapa DMM","dmm.noDef":"DMRun: Nenhuma defini\xE7\xE3o encontrada para {path}","web.dmi.loading":"Carregando DMI...","web.dmi.copySnippet":"Copiar DM","web.dmi.copySnippetTip":"Copiar trecho DM de icon e icon_state","web.dmi.importPng":"Importar PNG","web.dmi.importPngTip":"Importar PNG para o quadro atual","web.dmi.exportPng":"Exportar PNG","web.dmi.exportPngTip":"Exportar quadro atual como PNG","web.dmi.saveReload":"Salvar e Recarregar","web.dmi.saveReloadTip":"Salvar DMI e executar hot reload no servidor DMRun","web.dmi.filterPlaceholder":"Filtrar icon_state...","web.dmi.addState":"+ Estado","web.dmi.dupState":"Dup","web.dmi.delState":"Excl","web.dmi.moveUp":"Mover para cima","web.dmi.moveDown":"Mover para baixo","web.dmi.pencil":"L\xE1pis","web.dmi.eraser":"Borracha","web.dmi.fill":"Balde","web.dmi.dropper":"Conta-gotas","web.dmi.line":"Linha","web.dmi.rect":"Ret\xE2ng.","web.dmi.undo":"Desfazer","web.dmi.redo":"Refazer","web.dmi.mirrorX":"Espelho X","web.dmi.mirrorY":"Espelho Y","web.dmi.grid":"Grade","web.dmi.onion":"Cebola","web.dmi.flipH":"Inverter H","web.dmi.flipV":"Inverter V","web.dmi.rotCW":"Girar 90\xB0","web.dmi.clear":"Limpar","web.dmi.zoom":"Zoom","web.dmi.ready":"Pronto (codec Rust DMI sem perdas do DMRun)","web.dmi.unsaved":"Altera\xE7\xF5es n\xE3o salvas (Ctrl+S para salvar)","web.dmi.savingReload":"Salvando e recarregando...","web.dmi.loaded":"Carregado ({bytes} B)","web.dmi.saved":"Salvo ({bytes} B, {count} estado(s))","web.dmi.animPreview":"Pr\xE9via da anima\xE7\xE3o","web.dmi.pause":"Pausar","web.dmi.play":"Reproduzir","web.dmi.frameLabel":"Quadro {cur}/{total}","web.dmi.dirLabel":"Dir: {label} ({byond})","web.dmi.direction":"Dire\xE7\xE3o","web.dmi.dir1":"1 dir","web.dmi.dir4":"4 dirs","web.dmi.dir8":"8 dirs","web.dmi.stateProps":"Propriedades do estado","web.dmi.name":"Nome","web.dmi.loop":"Loop","web.dmi.hotspot":"Hotspot","web.dmi.rewind":"Rebobinar","web.dmi.movement":"Movimento","web.dmi.addFrame":"+ Quadro","web.dmi.dupFrame":"Dup quadro","web.dmi.delFrame":"Excl quadro","web.dmi.colorPalette":"Cor e Paleta","web.dmi.sheetColors":"Cores da planilha","web.dmi.stateCount":"{count} estado(s)","web.dmi.sheetDims":"{w}\xD7{h} (planilha {sw}\xD7{sh})","web.dmi.defaultEmptyState":"(estado vazio padr\xE3o)","web.dmi.delayTip":"Atraso em d\xE9cimos de segundo (1 = 100ms)","web.dmi.dirS":"S","web.dmi.dirN":"N","web.dmi.dirE":"L","web.dmi.dirW":"O","web.dmi.dirSE":"SE","web.dmi.dirSW":"SO","web.dmi.dirNE":"NE","web.dmi.dirNW":"NO","web.dmm.loading":"Carregando mapa e sprites...","web.dmm.openRaw":"Abrir texto .dmm","web.dmm.zoom":"Zoom","web.dmm.fit":"Ajustar","web.dmm.reset1x":"100%","web.dmm.panMode":"Mover","web.dmm.panHint":"Roda: zoom \xB7 Arrastar dir./meio ou Espa\xE7o+arrastar: mover \xB7 Clique: inspecionar","web.dmm.layerArea":"\xC1reas","web.dmm.layerTurf":"Turfs","web.dmm.layerObj":"Objetos","web.dmm.layerMob":"Mobs","web.dmm.layerHelper":"Auxiliares","web.dmm.layerGrid":"Grade","web.dmm.minimap":"Minimapa","web.dmm.spritesProgress":"Sprites: {loaded}/{total}","web.dmm.spritesReady":"{total} DMI carregado(s)","web.dmm.noDme":"Sem .dme indexado (cores padr\xE3o)","web.dmm.openDmi":"Editar DMI","web.dmm.searchTitle":"Pesquisar prefabs no mapa","web.dmm.searchBtn":"Buscar","web.dmm.clearSearch":"Limpar","web.dmm.legend":"Legenda","web.dmm.clickHint":"Clique em qualquer tile no mapa para inspecionar sprites, prefabs e vari\xE1veis.","web.dmm.counts":"{turfs} turfs \xB7 {objs} objs \xB7 {mobs} mobs","web.dmm.tileHeader":"Tile ({x}, {y}, {z}) \xB7 chave={key}","web.dmm.gotoTip":"Clique para ir \xE0 defini\xE7\xE3o DM","web.dmm.searchHeader":"Busca '{query}': {count} resultado(s)","web.dmm.errorPrefix":"Erro: ","toolchain.downloadBtn":"Baixar toolchain","toolchain.selectBtn":"Localizar bin\xE1rio...","toolchain.downloading":"Baixando toolchain DMRun ({platform})...","toolchain.downloaded":"Toolchain DMRun instalado em {dir}. Reiniciando servidor de linguagem...","toolchain.downloadFailed":"Falha ao baixar toolchain DMRun: {error}","toolchain.unsupported":"N\xE3o h\xE1 bin\xE1rios pr\xE9-compilados do DMRun para {platform}. Compile com `cargo build --release -p dmrun-lsp` ou defina `dmrun.lspPath`.","dme.selectPlaceholder":"Selecione o projeto .dme ativo para LSP, execu\xE7\xE3o e depura\xE7\xE3o","panel.noDme":"Nenhum .dme","panel.none":"Nenhum","panel.autoTag":"auto","panel.lspRunning":"Em execu\xE7\xE3o","panel.lspStarting":"Iniciando...","panel.lspStopped":"Parado","panel.lspMissing":"N\xE3o instalado","panel.secActions":"A\xE7\xF5es r\xE1pidas","panel.actRunWorld":"Iniciar mundo (Hot Reload)","panel.actRunWorldTip":"Iniciar servidor DMRun com --lenient --hot-reload e abrir o cliente web no navegador","panel.actOpenWebClient":"Abrir cliente web","panel.actOpenWebClientTip":"Abrir o mundo no navegador (navegador externo recomendado para WebGPU/WebGL2 completo)","panel.browserExternal":"Navegador","panel.browserBuiltin":"VS Code","panel.actDebugWorld":"Depurar mundo (F5)","panel.actDebugWorldTip":"Iniciar depurador DMRun DAP com breakpoints","panel.actHotReload":"Hot Reload do servidor","panel.actOpenStudio":"Abrir DMRun Studio","panel.actPreviewDmm":"Visualizar mapa DMM","panel.actPreviewDmmTip":"Abrir visualizador interativo de mapas DMM com sprites completos","panel.actCreateDmi":"Nova planilha DMI","panel.actCreateDmiTip":"Criar novo arquivo .dmi e abrir o editor de pixels","panel.secEnv":"Projeto e Toolchain","panel.envDme":".dme ativo","panel.envDefines":"Defines (-D)","panel.envDefinesTip":"Macros de pr\xE9-processador (detecta -D CBT automaticamente em SS13/TG). Clique para configurar.","panel.envLsp":"Servidor de linguagem","panel.envLspRestartTip":"Clique para reiniciar dmrun-lsp","panel.envLspDownloadTip":"Clique para baixar o toolchain do DMRun","panel.actRestartLsp":"Reiniciar servidor de linguagem","panel.actDownloadToolchain":"Baixar / Atualizar toolchain","panel.actSettings":"Configura\xE7\xF5es do DMRun","panel.envWorldPort":"Porta do mundo","panel.envStudioPort":"Porta do Studio","panel.envPortTip":"Clique para alterar a porta (ex.: 8888) ou a URL completa","panel.envRuntime":"Runtime do servidor (dmrun)","panel.runtimeReady":"Pronto","panel.envRuntimeReadyTip":"Bin\xE1rio dmrun encontrado \u2014 clique para abrir configura\xE7\xF5es","panel.envRuntimeDownloadTip":"Clique para baixar o runtime pr\xE9-compilado do DMRun (sem precisar do reposit\xF3rio)","panel.actDownloadRuntime":"Baixar / Atualizar runtime DMRun","port.worldTitle":"Configurar porta / URL do servidor do mundo","port.studioTitle":"Configurar porta / URL do DMRun Studio","port.prompt":"Digite uma porta (ex.: 8888) ou URL completa (atual: {current})","port.invalid":"Porta ou URL inv\xE1lida. Digite uma porta (1\u201365535) ou URL http(s)://.","port.updated":"Endere\xE7o DMRun atualizado para {url}.","runtime.downloadBtn":"Baixar runtime DMRun","runtime.downloading":"Baixando runtime DMRun ({platform})...","runtime.downloaded":"Runtime do servidor DMRun instalado em {file}.","runtime.downloadFailed":"Falha ao baixar runtime DMRun: {error}","runtime.unsupported":"N\xE3o h\xE1 runtime pr\xE9-compilado do DMRun para {platform}. Defina `dmrun.binPath`.","webClient.waiting":"Iniciando {label} \u2014 abrir\xE1 {url} assim que ficar pronto...","webClient.notResponding":"O servidor de mundo DMRun n\xE3o est\xE1 respondendo em {url}.","webClient.launchBtn":"Iniciar mundo agora","webClient.openAnywayBtn":"Abrir mesmo assim"};var MESSAGES_EN={"status.title":"DMRun Studio","status.tooltip":`Click to open DMRun Studio ({studioUrl})
LSP: {lspSummary}
Admin Reload: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: Could not locate 'dmrun-lsp'. Build it (`cargo build --release -p dmrun-lsp`) or set `dmrun.lspPath`.","lsp.notFoundShort":"dmrun-lsp not found","lsp.started":"DMRun: Language server started ({name} {version}).","lsp.startFailed":"DMRun: Failed to start dmrun-lsp: {error}","dap.notFound":"DMRun: Could not locate 'dmrun-dap'. Build with `cargo build --release -p dmrun-lsp` or set `dmrun.dapPath`.","bin.notFound":"DMRun: Could not locate 'dmrun' binary. Build with `cargo build --release -p dmrun` or set `dmrun.binPath`.","studio.notResponding":"DMRun Studio is not responding at {url}.","studio.launchBtn":"Launch dmrun studio in Terminal","studio.openAnywayBtn":"Open URL Anyway","studio.starting":"DMRun Studio starting in terminal \u2014 open {url} once ready.","reload.forbidden":"DMRun Hot Reload forbidden (HTTP 403). Check `dmrun.adminToken` (DMRUN_ADMIN_TOKEN).","reload.unavailable":"DMRun Hot Reload unavailable (HTTP 404). Start the server with `--hot-reload`.","reload.httpFailed":"DMRun Hot Reload failed (HTTP {status}): {body}","reload.failed":"DMRun Hot Reload failed ({ms}): {error}","reload.success":"DMRun Hot Reload: {summary} in {ms}{suffix}","reload.rebootSuffix":" ({count} structural change requires reboot)","reload.unreachable":"DMRun Hot Reload could not reach {endpoint}: {error}","reload.procs":"{count} proc(s)","reload.assets":"{count} asset(s)","reload.skin":"skin","run.noDme":"DMRun: No .dme file found in the current workspace.","run.pickDme":"Select a .dme world to launch with DMRun (--lenient --hot-reload)","tree.globalProcs":"Global Procs","tree.globalVars":"Global Vars","tree.macros":"Macros (#define)","tree.dmiGroup":"DMI Sprite Sheets (.dmi)","tree.dmmGroup":"DMM Maps (.dmm)","tree.builtinsMsg":"DM Object Tree: Built-in types/members {state}.","tree.inheritedMsg":"DM Object Tree: Inherited members {state}.","tree.shown":"shown","tree.hidden":"hidden","tree.filterTitle":"Filter DM Object Tree","tree.filterPrompt":"Enter type path substring (leave empty to clear filter)","tree.notInType":"Cursor is not inside a DM type definition.","tree.assetsFilterTitle":"Filter Workspace Assets (.dmi / .dmm)","tree.assetsFilterPrompt":"Enter filename substring (leave empty to clear)","tree.gotoDef":"Go to Definition","tree.openDmiEditor":"Open in DMRun DMI Editor","tree.previewDmm":"Preview DMM Map","dmi.createLabel":"Create DMI","dmi.pickDims":"Select DMI cell dimensions","dmi.dim32Desc":"Standard SS13 tile / item icon","dmi.dim64Desc":"Large sprite / vehicle / boss","dmi.dim16Desc":"Small HUD / mini icon","dmi.dim48Desc":"Tall mob / medium machinery","dmi.dimCustomLabel":"Custom...","dmi.dimCustomDesc":"Enter custom width\xD7height","dmi.dimCustomTitle":"Custom DMI Dimensions","dmi.dimCustomPrompt":"Enter WIDTHxHEIGHT (e.g. 32x64)","dmi.dimInvalid":"Invalid dimensions format. Use WIDTHxHEIGHT (e.g. 32x32).","dmi.stateTitle":"Initial Icon State Name","dmi.statePrompt":"Leave empty for default state","dmi.pickDirs":"Select number of directions","dmi.dir1Desc":"Single direction (South)","dmi.dir4Desc":"4 cardinal directions (S, N, E, W)","dmi.dir8Desc":"8 directions (including diagonals)","dmi.createFailed":"Failed to create DMI: {error}","dmi.copiedSnippet":'Copied DM icon snippet for "{target}"',"dmi.saveReloadFailed":"DMRun DMI Save & Hot Reload failed: {error}","dmi.importLabel":"Import into Current Frame","dmi.importFailed":"Failed to read image: {error}","dmi.exportLabel":"Export PNG","dmi.exportedPng":"Exported PNG to {file}","dmi.exportFailed":"Failed to export PNG: {error}","dmm.panelTitle":"Map: {name}","dmm.openLabel":"Preview DMM Map","dmm.noDef":"DMRun: No definition found for {path}","web.dmi.loading":"Loading DMI...","web.dmi.copySnippet":"Copy DM Snippet","web.dmi.copySnippetTip":"Copy icon & icon_state DM snippet","web.dmi.importPng":"Import PNG","web.dmi.importPngTip":"Import PNG into active frame","web.dmi.exportPng":"Export PNG","web.dmi.exportPngTip":"Export active frame as PNG","web.dmi.saveReload":"Save & Hot Reload","web.dmi.saveReloadTip":"Save DMI and hot-reload DMRun server","web.dmi.filterPlaceholder":"Filter icon states...","web.dmi.addState":"+ State","web.dmi.dupState":"Dup","web.dmi.delState":"Del","web.dmi.moveUp":"Move state up","web.dmi.moveDown":"Move state down","web.dmi.pencil":"Pencil","web.dmi.eraser":"Eraser","web.dmi.fill":"Fill","web.dmi.dropper":"Pick","web.dmi.line":"Line","web.dmi.rect":"Rect","web.dmi.undo":"Undo","web.dmi.redo":"Redo","web.dmi.mirrorX":"Mir-X","web.dmi.mirrorY":"Mir-Y","web.dmi.grid":"Grid","web.dmi.onion":"Onion","web.dmi.flipH":"FlipH","web.dmi.flipV":"FlipV","web.dmi.rotCW":"Rot90","web.dmi.clear":"Clear","web.dmi.zoom":"Zoom","web.dmi.ready":"Ready (DMRun lossless Rust DMI codec)","web.dmi.unsaved":"Unsaved changes (Ctrl+S to save)","web.dmi.savingReload":"Saving & Hot Reloading...","web.dmi.loaded":"Loaded ({bytes} B)","web.dmi.saved":"Saved ({bytes} B, {count} state(s))","web.dmi.animPreview":"Animation Preview","web.dmi.pause":"Pause","web.dmi.play":"Play","web.dmi.frameLabel":"Frame {cur}/{total}","web.dmi.dirLabel":"Dir: {label} ({byond})","web.dmi.direction":"Direction","web.dmi.dir1":"1 dir","web.dmi.dir4":"4 dirs","web.dmi.dir8":"8 dirs","web.dmi.stateProps":"State Properties","web.dmi.name":"Name","web.dmi.loop":"Loop","web.dmi.hotspot":"Hotspot","web.dmi.rewind":"Rewind","web.dmi.movement":"Movement","web.dmi.addFrame":"+ Frame","web.dmi.dupFrame":"Dup Frame","web.dmi.delFrame":"Del Frame","web.dmi.colorPalette":"Color & Palette","web.dmi.sheetColors":"Sheet Colors","web.dmi.stateCount":"{count} state(s)","web.dmi.sheetDims":"{w}\xD7{h} (sheet {sw}\xD7{sh})","web.dmi.defaultEmptyState":"(default empty state)","web.dmi.delayTip":"Frame delay in deciseconds (1 = 100ms)","web.dmi.dirS":"S","web.dmi.dirN":"N","web.dmi.dirE":"E","web.dmi.dirW":"W","web.dmi.dirSE":"SE","web.dmi.dirSW":"SW","web.dmi.dirNE":"NE","web.dmi.dirNW":"NW","web.dmm.loading":"Loading map & sprites...","web.dmm.openRaw":"Open Raw .dmm","web.dmm.zoom":"Zoom","web.dmm.fit":"Fit","web.dmm.reset1x":"100%","web.dmm.panMode":"Pan","web.dmm.panHint":"Wheel: zoom \xB7 Right/Middle drag or Space+drag: pan \xB7 Click: inspect","web.dmm.layerArea":"Areas","web.dmm.layerTurf":"Turfs","web.dmm.layerObj":"Objs","web.dmm.layerMob":"Mobs","web.dmm.layerHelper":"Helpers","web.dmm.layerGrid":"Grid","web.dmm.minimap":"Minimap","web.dmm.spritesProgress":"Sprites: {loaded}/{total}","web.dmm.spritesReady":"{total} DMI sheet(s)","web.dmm.noDme":"No .dme indexed (fallback colors)","web.dmm.openDmi":"Edit DMI","web.dmm.searchTitle":"Search Prefabs in Map","web.dmm.searchBtn":"Find","web.dmm.clearSearch":"Clear","web.dmm.legend":"Legend","web.dmm.clickHint":"Click any tile on the map to inspect its prefab stack, rendered sprites, and variable overrides.","web.dmm.counts":"{turfs} turfs \xB7 {objs} objs \xB7 {mobs} mobs","web.dmm.tileHeader":"Tile ({x}, {y}, {z}) \xB7 key={key}","web.dmm.gotoTip":"Click to jump to DM definition","web.dmm.searchHeader":"Search '{query}': {count} match(es)","web.dmm.errorPrefix":"Error: ","toolchain.downloadBtn":"Download Toolchain","toolchain.selectBtn":"Locate Binary...","toolchain.downloading":"Downloading DMRun toolchain ({platform})...","toolchain.downloaded":"DMRun toolchain installed to {dir}. Restarting language server...","toolchain.downloadFailed":"Failed to download DMRun toolchain: {error}","toolchain.unsupported":"No prebuilt DMRun toolchain asset is available for {platform}. Build from source with `cargo build --release -p dmrun-lsp` or set `dmrun.lspPath`.","dme.selectPlaceholder":"Select active .dme project for DMRun LSP, Launch & Debug","panel.noDme":"No .dme found","panel.none":"None","panel.autoTag":"auto","panel.lspRunning":"Running","panel.lspStarting":"Starting...","panel.lspStopped":"Stopped","panel.lspMissing":"Not installed","panel.secActions":"Quick Actions","panel.actRunWorld":"Launch World (Hot Reload)","panel.actRunWorldTip":"Start DMRun server with --lenient --hot-reload and active defines, then open Web Client in browser","panel.actOpenWebClient":"Open Web Client","panel.actOpenWebClientTip":"Open the running DMRun world in your browser (external browser recommended for full WebGPU/WebGL2)","panel.browserExternal":"Browser","panel.browserBuiltin":"VS Code","panel.actDebugWorld":"Debug World (F5)","panel.actDebugWorldTip":"Start DMRun DAP debugger with breakpoints & active defines","panel.actHotReload":"Hot Reload Server","panel.actOpenStudio":"Open DMRun Studio","panel.actPreviewDmm":"Preview DMM Map","panel.actPreviewDmmTip":"Open full-icon interactive DMM map viewer","panel.actCreateDmi":"New DMI Sprite Sheet","panel.actCreateDmiTip":"Create a new .dmi sprite sheet and open pixel editor","panel.secEnv":"Project & Toolchain","panel.envDme":"Active .dme","panel.envDefines":"Defines (-D)","panel.envDefinesTip":"Preprocessor defines (auto-detects -D CBT for SS13 / TG codebases). Click to configure.","panel.envLsp":"Language Server","panel.envLspRestartTip":"Click to restart dmrun-lsp","panel.envLspDownloadTip":"Click to download prebuilt DMRun toolchain","panel.actRestartLsp":"Restart Language Server","panel.actDownloadToolchain":"Download / Update Toolchain","panel.actSettings":"DMRun Settings","panel.envWorldPort":"World Port","panel.envStudioPort":"Studio Port","panel.envPortTip":"Click to change port number (e.g. 8888) or full URL","panel.envRuntime":"Server Runtime (dmrun)","panel.runtimeReady":"Ready","panel.envRuntimeReadyTip":"dmrun runtime found \u2014 click to configure path or download update","panel.envRuntimeDownloadTip":"Click to download prebuilt DMRun server runtime (no repo required)","panel.actDownloadRuntime":"Download / Update Server Runtime","port.worldTitle":"Set DMRun World Server Port / URL","port.studioTitle":"Set DMRun Studio Port / URL","port.prompt":"Enter a port number (e.g. 8888) or full URL (current: {current})","port.invalid":"Invalid port or URL. Enter a port (1-65535) or an http(s):// URL.","port.updated":"DMRun endpoint updated to {url}.","runtime.downloadBtn":"Download DMRun Runtime","runtime.downloading":"Downloading DMRun runtime ({platform})...","runtime.downloaded":"DMRun server runtime installed at {file}.","runtime.downloadFailed":"Failed to download DMRun runtime: {error}","runtime.unsupported":"No prebuilt DMRun runtime is available for {platform}. Set `dmrun.binPath` or build from source.","webClient.waiting":"Starting {label} \u2014 will open {url} once ready...","webClient.notResponding":"DMRun world server is not responding at {url}.","webClient.launchBtn":"Launch World Now","webClient.openAnywayBtn":"Open Anyway"},MESSAGES_ZH_CN={"status.title":"DMRun \u5DE5\u574A","status.tooltip":`\u70B9\u51FB\u6253\u5F00 DMRun Studio ({studioUrl})
\u8BED\u8A00\u670D\u52A1: {lspSummary}
\u70ED\u91CD\u8F7D\u7AEF\u70B9: {adminUrl}/admin/reload`,"lsp.notFound":"DMRun: \u672A\u627E\u5230 'dmrun-lsp'\u3002\u8BF7\u5148\u6267\u884C `cargo build --release -p dmrun-lsp` \u6216\u5728\u8BBE\u7F6E\u4E2D\u6307\u5B9A `dmrun.lspPath`\u3002","lsp.notFoundShort":"\u672A\u627E\u5230 dmrun-lsp","lsp.started":"DMRun: \u8BED\u8A00\u670D\u52A1\u5668\u5DF2\u542F\u52A8 ({name} {version})\u3002","lsp.startFailed":"DMRun: \u542F\u52A8 dmrun-lsp \u5931\u8D25: {error}","dap.notFound":"DMRun: \u672A\u627E\u5230 'dmrun-dap'\u3002\u8BF7\u5148\u6267\u884C `cargo build --release -p dmrun-lsp` \u6216\u8BBE\u7F6E `dmrun.dapPath`\u3002","bin.notFound":"DMRun: \u672A\u627E\u5230 'dmrun' \u4E3B\u7A0B\u5E8F\u3002\u8BF7\u5148\u6267\u884C `cargo build --release -p dmrun` \u6216\u8BBE\u7F6E `dmrun.binPath`\u3002","studio.notResponding":"DMRun Studio \u5728 {url} \u672A\u54CD\u5E94\u3002","studio.launchBtn":"\u5728\u7EC8\u7AEF\u4E2D\u542F\u52A8 dmrun studio","studio.openAnywayBtn":"\u4ECD\u7136\u6253\u5F00\u7F51\u5740","studio.starting":"\u6B63\u5728\u7EC8\u7AEF\u542F\u52A8 DMRun Studio\uFF0C\u5C31\u7EEA\u540E\u53EF\u8BBF\u95EE {url}\u3002","reload.forbidden":"DMRun \u70ED\u91CD\u8F7D\u88AB\u62D2\u7EDD (HTTP 403)\u3002\u8BF7\u68C0\u67E5 `dmrun.adminToken` (DMRUN_ADMIN_TOKEN)\u3002","reload.unavailable":"DMRun \u70ED\u91CD\u8F7D\u4E0D\u53EF\u7528 (HTTP 404)\u3002\u8BF7\u786E\u4FDD\u670D\u52A1\u5668\u4EE5 `--hot-reload` \u542F\u52A8\u3002","reload.httpFailed":"DMRun \u70ED\u91CD\u8F7D\u5931\u8D25 (HTTP {status}): {body}","reload.failed":"DMRun \u70ED\u91CD\u8F7D\u5931\u8D25 ({ms}): {error}","reload.success":"DMRun \u70ED\u91CD\u8F7D\u5B8C\u6210: {summary}\uFF0C\u8017\u65F6 {ms}{suffix}","reload.rebootSuffix":"\uFF08{count} \u5904\u7ED3\u6784\u6027\u53D8\u66F4\u9700\u8981\u91CD\u542F\u751F\u6548\uFF09","reload.unreachable":"DMRun \u70ED\u91CD\u8F7D\u65E0\u6CD5\u8FDE\u63A5 {endpoint}: {error}","reload.procs":"{count} \u4E2A proc","reload.assets":"{count} \u4E2A\u8D44\u6E90","reload.skin":"\u76AE\u80A4","run.noDme":"DMRun: \u5F53\u524D\u5DE5\u4F5C\u533A\u672A\u627E\u5230 .dme \u6587\u4EF6\u3002","run.pickDme":"\u9009\u62E9\u8981\u4EE5\u70ED\u91CD\u8F7D\u6A21\u5F0F\u542F\u52A8\u7684 .dme \u4E16\u754C (--lenient --hot-reload)","tree.globalProcs":"\u5168\u5C40\u8FC7\u7A0B (Global Procs)","tree.globalVars":"\u5168\u5C40\u53D8\u91CF (Global Vars)","tree.macros":"\u5B8F\u5B9A\u4E49 (#define)","tree.dmiGroup":"DMI \u7CBE\u7075\u8868 (.dmi)","tree.dmmGroup":"DMM \u5730\u56FE (.dmm)","tree.builtinsMsg":"DM \u5BF9\u8C61\u6811: \u5DF2{state}\u5185\u7F6E\u7C7B\u578B\u4E0E\u6210\u5458\u3002","tree.inheritedMsg":"DM \u5BF9\u8C61\u6811: \u5DF2{state}\u7EE7\u627F\u7684\u53D8\u91CF\u4E0E\u8FC7\u7A0B\u3002","tree.shown":"\u663E\u793A","tree.hidden":"\u9690\u85CF","tree.filterTitle":"\u7B5B\u9009 DM \u5BF9\u8C61\u6811","tree.filterPrompt":"\u8F93\u5165\u7C7B\u578B\u8DEF\u5F84\u5173\u952E\u8BCD\uFF08\u7559\u7A7A\u6E05\u9664\u7B5B\u9009\uFF09","tree.notInType":"\u5F53\u524D\u5149\u6807\u4E0D\u5728 DM \u7C7B\u578B\u5B9A\u4E49\u5757\u5185\u3002","tree.assetsFilterTitle":"\u7B5B\u9009\u5DE5\u4F5C\u533A\u8D44\u6E90 (.dmi / .dmm)","tree.assetsFilterPrompt":"\u8F93\u5165\u6587\u4EF6\u540D\u5173\u952E\u8BCD\uFF08\u7559\u7A7A\u6E05\u9664\u7B5B\u9009\uFF09","tree.gotoDef":"\u8F6C\u5230\u5B9A\u4E49","tree.openDmiEditor":"\u5728 DMRun DMI \u7F16\u8F91\u5668\u4E2D\u6253\u5F00","tree.previewDmm":"\u9884\u89C8 DMM \u5730\u56FE","dmi.createLabel":"\u521B\u5EFA DMI","dmi.pickDims":"\u9009\u62E9 DMI \u5355\u4E2A\u56FE\u6807\u5C3A\u5BF8","dmi.dim32Desc":"\u6807\u51C6 SS13 \u5730\u683C / \u7269\u54C1\u56FE\u6807","dmi.dim64Desc":"\u5927\u578B\u7CBE\u7075 / \u8F7D\u5177 / Boss","dmi.dim16Desc":"\u8FF7\u4F60 HUD / \u5C0F\u56FE\u6807","dmi.dim48Desc":"\u9AD8\u5927\u751F\u7269 / \u4E2D\u578B\u673A\u68B0","dmi.dimCustomLabel":"\u81EA\u5B9A\u4E49...","dmi.dimCustomDesc":"\u624B\u52A8\u8F93\u5165 \u5BBD\xD7\u9AD8","dmi.dimCustomTitle":"\u81EA\u5B9A\u4E49 DMI \u5C3A\u5BF8","dmi.dimCustomPrompt":"\u8BF7\u8F93\u5165 \u5BBDx\u9AD8\uFF08\u4F8B\u5982 32x64\uFF09","dmi.dimInvalid":"\u5C3A\u5BF8\u683C\u5F0F\u65E0\u6548\uFF0C\u8BF7\u4F7F\u7528 \u5BBDx\u9AD8\uFF08\u4F8B\u5982 32x32\uFF09\u3002","dmi.stateTitle":"\u521D\u59CB icon_state \u540D\u79F0","dmi.statePrompt":"\u7559\u7A7A\u5219\u521B\u5EFA\u9ED8\u8BA4\u7A7A\u72B6\u6001","dmi.pickDirs":"\u9009\u62E9\u65B9\u5411\u6570\u91CF","dmi.dir1Desc":"\u5355\u65B9\u5411\uFF08\u5357\uFF09","dmi.dir4Desc":"\u56DB\u65B9\u5411\uFF08\u5357\u3001\u5317\u3001\u4E1C\u3001\u897F\uFF09","dmi.dir8Desc":"\u516B\u65B9\u5411\uFF08\u542B\u659C\u5411\uFF09","dmi.createFailed":"\u521B\u5EFA DMI \u5931\u8D25: {error}","dmi.copiedSnippet":'\u5DF2\u590D\u5236 "{target}" \u7684 DM \u56FE\u6807\u4EE3\u7801\u7247\u6BB5',"dmi.saveReloadFailed":"DMRun DMI \u4FDD\u5B58\u5E76\u70ED\u91CD\u8F7D\u5931\u8D25: {error}","dmi.importLabel":"\u5BFC\u5165\u5230\u5F53\u524D\u5E27","dmi.importFailed":"\u8BFB\u53D6\u56FE\u7247\u5931\u8D25: {error}","dmi.exportLabel":"\u5BFC\u51FA PNG","dmi.exportedPng":"\u5DF2\u5BFC\u51FA PNG \u5230 {file}","dmi.exportFailed":"\u5BFC\u51FA PNG \u5931\u8D25: {error}","dmm.panelTitle":"\u5730\u56FE: {name}","dmm.openLabel":"\u9884\u89C8 DMM \u5730\u56FE","dmm.noDef":"DMRun: \u672A\u627E\u5230 {path} \u7684\u5B9A\u4E49","web.dmi.loading":"\u6B63\u5728\u52A0\u8F7D DMI...","web.dmi.copySnippet":"\u590D\u5236 DM \u4EE3\u7801","web.dmi.copySnippetTip":"\u590D\u5236 icon \u4E0E icon_state \u4EE3\u7801\u7247\u6BB5","web.dmi.importPng":"\u5BFC\u5165 PNG","web.dmi.importPngTip":"\u5BFC\u5165 PNG \u5230\u5F53\u524D\u5E27","web.dmi.exportPng":"\u5BFC\u51FA PNG","web.dmi.exportPngTip":"\u5C06\u5F53\u524D\u5E27\u5BFC\u51FA\u4E3A PNG","web.dmi.saveReload":"\u4FDD\u5B58\u5E76\u70ED\u91CD\u8F7D","web.dmi.saveReloadTip":"\u4FDD\u5B58 DMI \u5E76\u7ACB\u5373\u70ED\u91CD\u8F7D DMRun \u670D\u52A1\u5668","web.dmi.filterPlaceholder":"\u641C\u7D22 icon_state...","web.dmi.addState":"+ \u72B6\u6001","web.dmi.dupState":"\u590D\u5236","web.dmi.delState":"\u5220\u9664","web.dmi.moveUp":"\u4E0A\u79FB\u72B6\u6001","web.dmi.moveDown":"\u4E0B\u79FB\u72B6\u6001","web.dmi.pencil":"\u753B\u7B14","web.dmi.eraser":"\u6A61\u76AE","web.dmi.fill":"\u586B\u5145","web.dmi.dropper":"\u5438\u7BA1","web.dmi.line":"\u76F4\u7EBF","web.dmi.rect":"\u77E9\u5F62","web.dmi.undo":"\u64A4\u9500","web.dmi.redo":"\u91CD\u505A","web.dmi.mirrorX":"\u5DE6\u53F3\u955C\u50CF","web.dmi.mirrorY":"\u4E0A\u4E0B\u955C\u50CF","web.dmi.grid":"\u7F51\u683C","web.dmi.onion":"\u6D0B\u8471\u76AE","web.dmi.flipH":"\u6C34\u5E73\u7FFB\u8F6C","web.dmi.flipV":"\u5782\u76F4\u7FFB\u8F6C","web.dmi.rotCW":"\u987A\u8F6C90\xB0","web.dmi.clear":"\u6E05\u7A7A","web.dmi.zoom":"\u7F29\u653E","web.dmi.ready":"\u5C31\u7EEA\uFF08DMRun \u7EAF Rust \u65E0\u635F DMI \u7F16\u89E3\u7801\uFF09","web.dmi.unsaved":"\u6709\u672A\u4FDD\u5B58\u66F4\u6539\uFF08\u6309 Ctrl+S \u4FDD\u5B58\uFF09","web.dmi.savingReload":"\u6B63\u5728\u4FDD\u5B58\u5E76\u70ED\u91CD\u8F7D...","web.dmi.loaded":"\u5DF2\u52A0\u8F7D ({bytes} B)","web.dmi.saved":"\u5DF2\u4FDD\u5B58 ({bytes} B\uFF0C\u5171 {count} \u4E2A\u72B6\u6001)","web.dmi.animPreview":"\u52A8\u753B\u9884\u89C8","web.dmi.pause":"\u6682\u505C","web.dmi.play":"\u64AD\u653E","web.dmi.frameLabel":"\u7B2C {cur}/{total} \u5E27","web.dmi.dirLabel":"\u65B9\u5411: {label} ({byond})","web.dmi.direction":"\u65B9\u5411","web.dmi.dir1":"1 \u65B9\u5411","web.dmi.dir4":"4 \u65B9\u5411","web.dmi.dir8":"8 \u65B9\u5411","web.dmi.stateProps":"\u72B6\u6001\u5C5E\u6027","web.dmi.name":"\u540D\u79F0","web.dmi.loop":"\u5FAA\u73AF","web.dmi.hotspot":"\u70ED\u70B9","web.dmi.rewind":"\u5F80\u8FD4\u64AD\u653E","web.dmi.movement":"\u79FB\u52A8\u72B6\u6001","web.dmi.addFrame":"+ \u52A0\u5E27","web.dmi.dupFrame":"\u590D\u5236\u5E27","web.dmi.delFrame":"\u5220\u5E27","web.dmi.colorPalette":"\u989C\u8272\u4E0E\u8C03\u8272\u677F","web.dmi.sheetColors":"\u5F53\u524D\u56FE\u96C6\u8272\u76D8","web.dmi.stateCount":"{count} \u4E2A\u72B6\u6001","web.dmi.sheetDims":"{w}\xD7{h}\uFF08\u56FE\u96C6 {sw}\xD7{sh}\uFF09","web.dmi.defaultEmptyState":"\uFF08\u9ED8\u8BA4\u7A7A\u72B6\u6001\uFF09","web.dmi.delayTip":"\u5E27\u5EF6\u8FDF\uFF08\u5355\u4F4D 0.1 \u79D2\uFF0C1 = 100ms\uFF09","web.dmi.dirS":"\u5357","web.dmi.dirN":"\u5317","web.dmi.dirE":"\u4E1C","web.dmi.dirW":"\u897F","web.dmi.dirSE":"\u4E1C\u5357","web.dmi.dirSW":"\u897F\u5357","web.dmi.dirNE":"\u4E1C\u5317","web.dmi.dirNW":"\u897F\u5317","web.dmm.loading":"\u6B63\u5728\u52A0\u8F7D\u5730\u56FE\u4E0E\u56FE\u6807...","web.dmm.openRaw":"\u6253\u5F00\u6E90\u7801 .dmm","web.dmm.zoom":"\u7F29\u653E","web.dmm.fit":"\u9002\u5E94\u7A97\u53E3","web.dmm.reset1x":"100%","web.dmm.panMode":"\u6293\u624B\u5E73\u79FB","web.dmm.panHint":"\u6EDA\u8F6E\u7F29\u653E \xB7 \u53F3\u952E/\u4E2D\u952E\u6216\u6309\u4F4F\u7A7A\u683C\u62D6\u62FD\u5E73\u79FB \xB7 \u5DE6\u952E\u70B9\u51FB\u68C0\u89C6\u5730\u683C","web.dmm.layerArea":"\u533A\u57DF","web.dmm.layerTurf":"\u5730\u683C","web.dmm.layerObj":"\u7269\u4F53","web.dmm.layerMob":"\u751F\u7269","web.dmm.layerHelper":"\u8F85\u52A9\u6807\u8BB0","web.dmm.layerGrid":"\u7F51\u683C","web.dmm.minimap":"\u5C0F\u5730\u56FE","web.dmm.spritesProgress":"\u56FE\u96C6\u52A0\u8F7D: {loaded}/{total}","web.dmm.spritesReady":"\u5DF2\u52A0\u8F7D {total} \u4E2A DMI","web.dmm.noDme":"\u672A\u7D22\u5F15 .dme\uFF08\u989C\u8272\u56DE\u9000\u6A21\u5F0F\uFF09","web.dmm.openDmi":"\u7F16\u8F91 DMI","web.dmm.searchTitle":"\u5728\u5730\u56FE\u4E2D\u641C\u7D22\u9884\u8BBE","web.dmm.searchBtn":"\u641C\u7D22","web.dmm.clearSearch":"\u6E05\u9664","web.dmm.legend":"\u56FE\u4F8B","web.dmm.clickHint":"\u70B9\u51FB\u5730\u56FE\u4E0A\u7684\u4EFB\u610F\u5730\u683C\uFF0C\u5373\u53EF\u67E5\u770B\u8BE5\u683C\u7684\u5B8C\u6574\u7CBE\u7075\u56FE\u6807\u3001\u9884\u8BBE\u6808\u4E0E\u53D8\u91CF\u8986\u76D6\u3002","web.dmm.counts":"{turfs} \u5730\u683C \xB7 {objs} \u7269\u54C1 \xB7 {mobs} \u751F\u7269","web.dmm.tileHeader":"\u5750\u6807 ({x}, {y}, {z}) \xB7 \u952E={key}","web.dmm.gotoTip":"\u70B9\u51FB\u8DF3\u8F6C\u5230 DM \u6E90\u7801\u5B9A\u4E49","web.dmm.searchHeader":"\u641C\u7D22 '{query}': \u5171 {count} \u5904\u5339\u914D","web.dmm.errorPrefix":"\u9519\u8BEF: ","toolchain.downloadBtn":"\u81EA\u52A8\u4E0B\u8F7D\u5DE5\u5177\u94FE","toolchain.selectBtn":"\u624B\u52A8\u9009\u62E9\u7A0B\u5E8F...","toolchain.downloading":"\u6B63\u5728\u4E0B\u8F7D DMRun \u5DE5\u5177\u94FE ({platform})...","toolchain.downloaded":"DMRun \u5DE5\u5177\u94FE\u5DF2\u5B89\u88C5\u81F3 {dir}\uFF0C\u6B63\u5728\u91CD\u542F\u8BED\u8A00\u670D\u52A1\u5668...","toolchain.downloadFailed":"\u4E0B\u8F7D DMRun \u5DE5\u5177\u94FE\u5931\u8D25: {error}","toolchain.unsupported":"\u5F53\u524D\u5E73\u53F0 ({platform}) \u6682\u65E0\u9884\u7F16\u8BD1 DMRun \u5DE5\u5177\u94FE\u3002\u8BF7\u4F7F\u7528 `cargo build --release -p dmrun-lsp` \u7F16\u8BD1\u6216\u8BBE\u7F6E `dmrun.lspPath`\u3002","dme.selectPlaceholder":"\u9009\u62E9\u5F53\u524D\u5DE5\u4F5C\u533A\u4F7F\u7528\u7684\u4E3B .dme \u5DE5\u7A0B\uFF08LSP / \u542F\u52A8 / \u8C03\u8BD5\u5171\u7528\uFF09","panel.noDme":"\u672A\u68C0\u6D4B\u5230 .dme","panel.none":"\u65E0","panel.autoTag":"\u81EA\u52A8","panel.lspRunning":"\u8FD0\u884C\u4E2D","panel.lspStarting":"\u542F\u52A8\u4E2D...","panel.lspStopped":"\u5DF2\u505C\u6B62","panel.lspMissing":"\u672A\u5B89\u88C5","panel.secActions":"\u4E00\u952E\u64CD\u4F5C","panel.actRunWorld":"\u4E00\u952E\u542F\u52A8\u4E16\u754C (\u70ED\u91CD\u8F7D)","panel.actRunWorldTip":"\u4EE5 --lenient --hot-reload \u53CA\u5F53\u524D\u5B8F\u5B9A\u4E49\u542F\u52A8 DMRun \u670D\u52A1\u5668\uFF0C\u5C31\u7EEA\u540E\u81EA\u52A8\u5728\u6D4F\u89C8\u5668\u6253\u5F00 Web \u7AEF","panel.actOpenWebClient":"\u6253\u5F00 Web \u5BA2\u6237\u7AEF","panel.actOpenWebClientTip":"\u5728\u6D4F\u89C8\u5668\u4E2D\u6253\u5F00\u5F53\u524D\u8FD0\u884C\u7684\u4E16\u754C\uFF08\u9ED8\u8BA4\u5916\u90E8\u6D4F\u89C8\u5668\uFF0C\u652F\u6301\u5B8C\u6574 WebGPU/WebGL2\uFF1B\u53EF\u5728\u8BBE\u7F6E\u4E2D\u6539\u5185\u7F6E\uFF09","panel.browserExternal":"\u5916\u90E8\u6D4F\u89C8\u5668","panel.browserBuiltin":"\u5185\u7F6E\u6D4F\u89C8\u5668","panel.actDebugWorld":"\u8C03\u8BD5\u4E16\u754C (F5)","panel.actDebugWorldTip":"\u542F\u52A8 DMRun DAP \u65AD\u70B9\u8C03\u8BD5\u4F1A\u8BDD","panel.actHotReload":"\u89E6\u53D1\u670D\u52A1\u5668\u70ED\u91CD\u8F7D","panel.actOpenStudio":"\u6253\u5F00 DMRun Studio","panel.actPreviewDmm":"\u9884\u89C8 DMM \u5730\u56FE","panel.actPreviewDmmTip":"\u6253\u5F00\u5B8C\u6574\u56FE\u6807\u4EA4\u4E92\u5F0F DMM \u5730\u56FE\u89C6\u56FE","panel.actCreateDmi":"\u65B0\u5EFA DMI \u7CBE\u7075\u56FE\u96C6","panel.actCreateDmiTip":"\u521B\u5EFA\u65B0\u7684 .dmi \u6587\u4EF6\u5E76\u6253\u5F00\u5185\u7F6E\u50CF\u7D20\u7F16\u8F91\u5668","panel.secEnv":"\u5DE5\u7A0B\u4E0E\u5DE5\u5177\u94FE","panel.envDme":"\u5F53\u524D .dme","panel.envDefines":"\u7F16\u8BD1\u5B8F (-D)","panel.envDefinesTip":"\u9884\u5904\u7406\u5B8F\u5B9A\u4E49\uFF08SS13/TG \u4EE3\u7801\u5E93\u9ED8\u8BA4\u81EA\u52A8\u6CE8\u5165 -D CBT\uFF09\u3002\u70B9\u51FB\u6253\u5F00\u8BBE\u7F6E\u3002","panel.envLsp":"\u8BED\u8A00\u670D\u52A1\u5668","panel.envLspRestartTip":"\u70B9\u51FB\u91CD\u542F dmrun-lsp","panel.envLspDownloadTip":"\u70B9\u51FB\u4E0B\u8F7D\u9884\u7F16\u8BD1 DMRun \u5DE5\u5177\u94FE","panel.actRestartLsp":"\u91CD\u542F\u8BED\u8A00\u670D\u52A1\u5668","panel.actDownloadToolchain":"\u4E0B\u8F7D / \u66F4\u65B0\u5DE5\u5177\u94FE","panel.actSettings":"\u6253\u5F00 DMRun \u8BBE\u7F6E","panel.envWorldPort":"\u4E16\u754C\u7AEF\u53E3","panel.envStudioPort":"Studio \u7AEF\u53E3","panel.envPortTip":"\u70B9\u51FB\u81EA\u7531\u4FEE\u6539\u7AEF\u53E3\u53F7\uFF08\u5982 8888\uFF09\u6216\u5B8C\u6574\u5730\u5740","panel.envRuntime":"\u5F15\u64CE\u8FD0\u884C\u65F6 (dmrun)","panel.runtimeReady":"\u5DF2\u5C31\u7EEA","panel.envRuntimeReadyTip":"\u5DF2\u627E\u5230 dmrun \u670D\u52A1\u5668\u7A0B\u5E8F\uFF0C\u70B9\u51FB\u53EF\u8C03\u6574\u8DEF\u5F84","panel.envRuntimeDownloadTip":"\u70B9\u51FB\u81EA\u52A8\u4E0B\u8F7D\u9884\u7F16\u8BD1 DMRun \u670D\u52A1\u5668\u8FD0\u884C\u65F6\uFF08\u65E0\u9700\u672C\u5730\u4ED3\u5E93\uFF09","panel.actDownloadRuntime":"\u4E0B\u8F7D / \u66F4\u65B0\u5F15\u64CE\u8FD0\u884C\u65F6 (dmrun)","port.worldTitle":"\u8BBE\u7F6E DMRun \u4E16\u754C\u670D\u52A1\u5668\u7AEF\u53E3 / \u5730\u5740","port.studioTitle":"\u8BBE\u7F6E DMRun Studio \u7AEF\u53E3 / \u5730\u5740","port.prompt":"\u8F93\u5165\u65B0\u7AEF\u53E3\u53F7\uFF08\u5982 8888\uFF09\u6216\u5B8C\u6574 URL\uFF08\u5F53\u524D\uFF1A{current}\uFF09","port.invalid":"\u7AEF\u53E3\u6216\u5730\u5740\u683C\u5F0F\u65E0\u6548\uFF0C\u8BF7\u8F93\u5165 1\u201365535 \u4E4B\u95F4\u7684\u7AEF\u53E3\u6216 http(s):// \u5730\u5740\u3002","port.updated":"DMRun \u670D\u52A1\u5730\u5740\u5DF2\u66F4\u65B0\u4E3A {url}\u3002","runtime.downloadBtn":"\u81EA\u52A8\u4E0B\u8F7D DMRun \u8FD0\u884C\u65F6","runtime.downloading":"\u6B63\u5728\u4E0B\u8F7D DMRun \u5F15\u64CE\u8FD0\u884C\u65F6 ({platform})...","runtime.downloaded":"DMRun \u5F15\u64CE\u8FD0\u884C\u65F6\u5DF2\u5B89\u88C5\u81F3 {file}\u3002","runtime.downloadFailed":"\u4E0B\u8F7D DMRun \u8FD0\u884C\u65F6\u5931\u8D25: {error}","runtime.unsupported":"\u5F53\u524D\u5E73\u53F0 ({platform}) \u6682\u65E0\u9884\u7F16\u8BD1 DMRun \u8FD0\u884C\u65F6\uFF0C\u8BF7\u624B\u52A8\u8BBE\u7F6E `dmrun.binPath` \u6216\u4ECE\u6E90\u7801\u7F16\u8BD1\u3002","webClient.waiting":"\u6B63\u5728\u542F\u52A8 {label}\uFF0C\u5C31\u7EEA\u540E\u5C06\u81EA\u52A8\u6253\u5F00 {url}...","webClient.notResponding":"DMRun \u4E16\u754C\u670D\u52A1\u5668\u5728 {url} \u5C1A\u672A\u54CD\u5E94\u3002","webClient.launchBtn":"\u7ACB\u5373\u542F\u52A8\u4E16\u754C","webClient.openAnywayBtn":"\u4ECD\u7136\u6253\u5F00"},LOCALE_TABLES={en:MESSAGES_EN,"zh-cn":MESSAGES_ZH_CN,"zh-tw":MESSAGES_ZH_TW,ja:MESSAGES_JA,ko:MESSAGES_KO,ru:MESSAGES_RU,es:MESSAGES_ES,"pt-br":MESSAGES_PT_BR};function matchLocaleTag(raw){let tag=raw.trim().toLowerCase().replace(/_/g,"-");return!tag||tag==="auto"?null:tag==="zh-tw"||tag==="zh-hk"||tag==="zh-mo"||tag==="zh-hant"||tag.startsWith("zh-hant-")?"zh-tw":tag==="zh"||tag==="zh-cn"||tag==="zh-sg"||tag==="zh-hans"||tag.startsWith("zh-")?"zh-cn":tag==="ja"||tag.startsWith("ja-")?"ja":tag==="ko"||tag.startsWith("ko-")?"ko":tag==="ru"||tag.startsWith("ru-")?"ru":tag==="es"||tag.startsWith("es-")?"es":tag==="pt"||tag==="pt-br"||tag.startsWith("pt-")?"pt-br":tag==="en"||tag.startsWith("en-")?"en":null}function resolveLocale(setting,envLang){return matchLocaleTag(setting??"")??matchLocaleTag(envLang??vscode.env?.language??"en")??"en"}function getActiveLocale(){let pref=vscode.workspace?.getConfiguration?.("dmrun")?.get("language","auto");return resolveLocale(pref,vscode.env?.language)}function t(key,vars,localeOverride){let locale=localeOverride??getActiveLocale(),text=(LOCALE_TABLES[locale]??MESSAGES_EN)[key]??MESSAGES_EN[key]??key;if(vars)for(let[k,v]of Object.entries(vars))text=text.replace(new RegExp(`\\{${k}\\}`,"g"),String(v));return text}function getWebviewMessages(prefix,localeOverride){let locale=localeOverride??getActiveLocale(),table=LOCALE_TABLES[locale]??MESSAGES_EN,out={};for(let key of Object.keys(MESSAGES_EN))key.startsWith(prefix)&&(out[key.slice(prefix.length)]=table[key]);return out}var DmiCustomDocument=class{uri;data;latestPayload=null;_onDidDispose=new vscode2.EventEmitter;onDidDispose=this._onDidDispose.event;constructor(uri,data){this.uri=uri,this.data=data}dispose(){this._onDidDispose.fire(),this._onDidDispose.dispose()}},DmiEditorProvider=class{static viewType="dmrun.dmiEditor";_onDidChangeCustomDocument=new vscode2.EventEmitter;onDidChangeCustomDocument=this._onDidChangeCustomDocument.event;panels=new Map;pendingSaveResolvers=new Map;host;constructor(host){this.host=host}async openCustomDocument(uri,openContext,_token){let targetPath=openContext.backupId&&fs.existsSync(openContext.backupId)?openContext.backupId:uri.fsPath,data=await this.host.bridge.inspectDmi(targetPath);return new DmiCustomDocument(uri,data)}async resolveCustomEditor(document,webviewPanel,_token){let key=document.uri.toString(),set=this.panels.get(key);set||(set=new Set,this.panels.set(key,set)),set.add(webviewPanel),webviewPanel.webview.options={enableScripts:!0},webviewPanel.webview.html=buildDmiWebviewHtml(webviewPanel.webview);let relPath=workspaceRelativeOrBase(document.uri.fsPath,this.host.getWorkspaceRoots()),sendInit=()=>{webviewPanel.webview.postMessage({type:"init",filePath:document.uri.fsPath,relPath,meta:document.data.meta,pngBase64:document.data.png_base64,sizeBytes:document.data.size_bytes})},msgSub=webviewPanel.webview.onDidReceiveMessage(async raw=>{if(!raw||typeof raw!="object")return;let msg=raw;switch(msg.type){case"ready":sendInit();break;case"edited":{let editId=typeof msg.editId=="number"?msg.editId:Date.now(),label=typeof msg.label=="string"?msg.label:"Edit DMI";msg.payload&&typeof msg.payload=="object"&&(document.latestPayload=msg.payload),this._onDidChangeCustomDocument.fire({document,label,undo:()=>{webviewPanel.webview.postMessage({type:"undo",editId})},redo:()=>{webviewPanel.webview.postMessage({type:"redo",editId})}});break}case"exportState":{let requestId=String(msg.requestId??""),pending=this.pendingSaveResolvers.get(requestId);if(pending)if(this.pendingSaveResolvers.delete(requestId),msg.error)pending.reject(new Error(String(msg.error)));else{let payload=msg.payload;document.latestPayload=payload,pending.resolve(payload)}break}case"copySnippet":{let stateName=String(msg.stateName??""),snippet=stateName?`icon = '${relPath}'
icon_state = "${stateName}"`:`icon = '${relPath}'`;await vscode2.env.clipboard.writeText(snippet),vscode2.window.showInformationMessage(t("dmi.copiedSnippet",{target:stateName||relPath}));break}case"saveAndHotReload":{try{msg.payload&&typeof msg.payload=="object"&&(document.latestPayload=msg.payload),await this.saveCustomDocument(document,{isCancellationRequested:!1,onCancellationRequested:()=>({dispose:()=>{}})}),await this.host.onHotReloadRequested(document.uri.fsPath)}catch(err){vscode2.window.showErrorMessage(t("dmi.saveReloadFailed",{error:err instanceof Error?err.message:String(err)}))}break}case"importPngRequest":{let picked=await vscode2.window.showOpenDialog({canSelectMany:!1,filters:{"PNG / DMI Images":["png","dmi"]},openLabel:t("dmi.importLabel")});if(picked&&picked[0])try{let rawBytes=fs.readFileSync(picked[0].fsPath);webviewPanel.webview.postMessage({type:"importPngData",dataUrl:`data:image/png;base64,${rawBytes.toString("base64")}`,fileName:path2.basename(picked[0].fsPath)})}catch(err){vscode2.window.showErrorMessage(t("dmi.importFailed",{error:err instanceof Error?err.message:String(err)}))}break}case"exportPngRequest":{let base64=String(msg.pngBase64??""),defaultName=String(msg.suggestedName??"sprite.png"),dest=await vscode2.window.showSaveDialog({defaultUri:vscode2.Uri.file(path2.join(path2.dirname(document.uri.fsPath),defaultName)),filters:{"PNG Image":["png"]},saveLabel:t("dmi.exportLabel")});if(dest)try{let stripped=base64.replace(/^data:image\/png;base64,/,"");fs.writeFileSync(dest.fsPath,Buffer.from(stripped,"base64")),vscode2.window.showInformationMessage(t("dmi.exportedPng",{file:path2.basename(dest.fsPath)}))}catch(err){vscode2.window.showErrorMessage(t("dmi.exportFailed",{error:err instanceof Error?err.message:String(err)}))}break}}});webviewPanel.onDidDispose(()=>{msgSub.dispose();let s=this.panels.get(key);s&&(s.delete(webviewPanel),s.size===0&&this.panels.delete(key))})}async requestPayloadFromPanel(document){let set=this.panels.get(document.uri.toString()),panel=set?Array.from(set)[0]:void 0;if(!panel)return document.latestPayload?document.latestPayload:{width:document.data.meta.width,height:document.data.meta.height,states:document.data.meta.states,png_base64:document.data.png_base64};let requestId=crypto.randomBytes(8).toString("hex");return new Promise((resolve2,reject)=>{let timer=setTimeout(()=>{this.pendingSaveResolvers.delete(requestId),document.latestPayload?resolve2(document.latestPayload):reject(new Error("Timed out collecting DMI sheet data from editor webview"))},1e4);this.pendingSaveResolvers.set(requestId,{resolve:payload=>{clearTimeout(timer),resolve2(payload)},reject:err=>{clearTimeout(timer),reject(err)}}),panel.webview.postMessage({type:"requestExport",requestId})})}async saveCustomDocument(document,_cancellation){let payload=await this.requestPayloadFromPanel(document),res=await this.host.bridge.saveDmi(document.uri.fsPath,payload);document.data=await this.host.bridge.inspectDmi(document.uri.fsPath);let set=this.panels.get(document.uri.toString());if(set)for(let p of set)p.webview.postMessage({type:"saved",bytesWritten:res.bytes_written,stateCount:res.state_count})}async saveCustomDocumentAs(document,destination,_cancellation){let payload=await this.requestPayloadFromPanel(document);await this.host.bridge.saveDmi(destination.fsPath,payload)}async revertCustomDocument(document,_cancellation){document.data=await this.host.bridge.inspectDmi(document.uri.fsPath),document.latestPayload=null;let relPath=workspaceRelativeOrBase(document.uri.fsPath,this.host.getWorkspaceRoots()),set=this.panels.get(document.uri.toString());if(set)for(let p of set)p.webview.postMessage({type:"init",filePath:document.uri.fsPath,relPath,meta:document.data.meta,pngBase64:document.data.png_base64,sizeBytes:document.data.size_bytes})}async backupCustomDocument(document,context,_cancellation){let payload=await this.requestPayloadFromPanel(document);return await this.host.bridge.saveDmi(context.destination.fsPath,payload),{id:context.destination.fsPath,delete:()=>{try{fs.unlinkSync(context.destination.fsPath)}catch{}}}}};function escHtml(s){return s.replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;")}function buildDmiWebviewHtml(webview){let nonce=crypto.randomBytes(16).toString("hex"),i18n=getWebviewMessages("web.dmi."),i18nJson=JSON.stringify(i18n).replace(/</g,"\\u003c");return`<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta http-equiv="Content-Security-Policy" content="${["default-src 'none'",`img-src ${webview.cspSource} data: blob:`,"style-src 'unsafe-inline'",`script-src 'nonce-${nonce}'`].join("; ")}" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>DMRun DMI Studio</title>
<style>
  :root {
    --bg: var(--vscode-editor-background, #1e1e1e);
    --panel: var(--vscode-sideBar-background, #252526);
    --border: var(--vscode-panel-border, #3c3c3c);
    --fg: var(--vscode-editor-foreground, #d4d4d4);
    --muted: var(--vscode-descriptionForeground, #9aa0a6);
    --accent: var(--vscode-button-background, #0e639c);
    --accent-fg: var(--vscode-button-foreground, #ffffff);
    --accent-hover: var(--vscode-button-hoverBackground, #1177bb);
    --input-bg: var(--vscode-input-background, #3c3c3c);
    --input-fg: var(--vscode-input-foreground, #cccccc);
    --input-border: var(--vscode-input-border, #4c4c4c);
    --list-active: var(--vscode-list-activeSelectionBackground, #094771);
    --list-hover: var(--vscode-list-hoverBackground, #2a2d2e);
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, sans-serif);
    font-size: 12px;
    user-select: none;
  }
  .app {
    display: grid;
    grid-template-columns: 230px 1fr 250px;
    grid-template-rows: 38px 1fr;
    width: 100%; height: 100%;
  }
  .topbar {
    grid-column: 1 / 4;
    display: flex; align-items: center; gap: 8px; padding: 0 10px;
    background: var(--panel); border-bottom: 1px solid var(--border);
    overflow-x: auto;
  }
  .topbar .title { font-weight: 600; font-family: var(--vscode-editor-font-family, monospace); white-space: nowrap; }
  .topbar .meta-badge {
    font-size: 11px; color: var(--muted); padding: 2px 6px;
    border: 1px solid var(--border); border-radius: 3px; white-space: nowrap;
  }
  .spacer { flex: 1; }
  button, select, input[type="text"], input[type="number"] {
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--input-border); border-radius: 3px;
    padding: 3px 7px; font-size: 12px; font-family: inherit;
  }
  button { cursor: pointer; display: inline-flex; align-items: center; gap: 4px; white-space: nowrap; }
  button:hover { background: var(--list-hover); }
  button.primary { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  button.primary:hover { background: var(--accent-hover); }
  button.active { background: var(--accent); color: var(--accent-fg); border-color: var(--accent); }
  button:disabled { opacity: 0.45; cursor: default; }

  .sidebar-left {
    background: var(--panel); border-right: 1px solid var(--border);
    display: flex; flex-direction: column; overflow: hidden;
  }
  .pane-header {
    padding: 6px 8px; border-bottom: 1px solid var(--border);
    display: flex; flex-direction: column; gap: 6px;
  }
  .row { display: flex; align-items: center; gap: 4px; flex-wrap: wrap; }
  .state-list { flex: 1; overflow-y: auto; padding: 4px; }
  .state-item {
    display: flex; align-items: center; gap: 8px; padding: 4px 6px;
    border-radius: 4px; cursor: pointer; margin-bottom: 2px;
  }
  .state-item:hover { background: var(--list-hover); }
  .state-item.selected { background: var(--list-active); color: #fff; }
  .state-thumb {
    width: 32px; height: 32px; flex-shrink: 0;
    image-rendering: pixelated; border: 1px solid var(--border);
    background-image: linear-gradient(45deg, #444 25%, transparent 25%),
      linear-gradient(-45deg, #444 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, #444 75%),
      linear-gradient(-45deg, transparent 75%, #444 75%);
    background-size: 8px 8px; background-position: 0 0, 0 4px, 4px -4px, -4px 0;
    background-color: #2a2a2a;
  }
  .state-info { min-width: 0; flex: 1; }
  .state-name { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .state-sub { font-size: 10px; opacity: 0.8; }

  .center {
    display: flex; flex-direction: column; overflow: hidden; background: var(--bg);
  }
  .toolbar {
    padding: 6px 8px; border-bottom: 1px solid var(--border);
    display: flex; align-items: center; gap: 5px; flex-wrap: wrap;
    background: var(--panel);
  }
  .sep { width: 1px; height: 18px; background: var(--border); margin: 0 2px; }
  .canvas-stage {
    flex: 1; overflow: auto; display: flex; align-items: center; justify-content: center;
    position: relative; padding: 20px;
  }
  .board-wrap {
    position: relative; display: inline-block;
    box-shadow: 0 4px 20px rgba(0, 0, 0, 0.45);
    border: 1px solid var(--border);
    background-image: linear-gradient(45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(-45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, #3c3c3c 75%),
      linear-gradient(-45deg, transparent 75%, #3c3c3c 75%);
    background-size: 16px 16px; background-position: 0 0, 0 8px, 8px -8px, -8px 0;
    background-color: #252526;
  }
  .board-wrap canvas {
    display: block; image-rendering: pixelated; image-rendering: crisp-edges;
  }
  #onionCanvas, #overlayCanvas {
    position: absolute; top: 0; left: 0; pointer-events: none;
  }
  #onionCanvas { opacity: 0.35; }
  .grid-overlay {
    position: absolute; inset: 0; pointer-events: none;
    background-image:
      linear-gradient(to right, rgba(255,255,255,0.14) 1px, transparent 1px),
      linear-gradient(to bottom, rgba(255,255,255,0.14) 1px, transparent 1px);
  }
  .statusbar {
    padding: 4px 10px; border-top: 1px solid var(--border);
    background: var(--panel); display: flex; align-items: center; gap: 12px;
    font-family: var(--vscode-editor-font-family, monospace); font-size: 11px; color: var(--muted);
  }
  .filmstrip {
    height: 92px; border-top: 1px solid var(--border); background: var(--panel);
    display: flex; align-items: center; gap: 6px; padding: 6px 8px; overflow-x: auto;
  }
  .frame-card {
    display: flex; flex-direction: column; align-items: center; gap: 3px;
    padding: 4px; border: 1px solid var(--border); border-radius: 4px; cursor: pointer;
    flex-shrink: 0; background: var(--bg);
  }
  .frame-card.selected { border-color: var(--accent); box-shadow: 0 0 0 1px var(--accent); }
  .frame-card canvas {
    width: 44px; height: 44px; image-rendering: pixelated;
    background-color: #252526;
  }
  .frame-delay { width: 46px; padding: 1px 3px; font-size: 10px; text-align: center; }

  .sidebar-right {
    background: var(--panel); border-left: 1px solid var(--border);
    overflow-y: auto; padding: 8px; display: flex; flex-direction: column; gap: 10px;
  }
  .card {
    border: 1px solid var(--border); border-radius: 4px; padding: 8px;
    background: var(--bg); display: flex; flex-direction: column; gap: 6px;
  }
  .card-title { font-weight: 600; font-size: 11px; text-transform: uppercase; letter-spacing: 0.4px; color: var(--muted); }
  .preview-box {
    display: flex; align-items: center; justify-content: center; padding: 8px;
    border: 1px solid var(--border); border-radius: 4px; min-height: 84px;
    background-image: linear-gradient(45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(-45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, #3c3c3c 75%),
      linear-gradient(-45deg, transparent 75%, #3c3c3c 75%);
    background-size: 12px 12px; background-position: 0 0, 0 6px, 6px -6px, -6px 0;
    background-color: #252526;
  }
  #previewCanvas { image-rendering: pixelated; }
  .compass { display: grid; grid-template-columns: repeat(3, 1fr); gap: 3px; }
  .compass button { justify-content: center; padding: 3px 0; font-size: 11px; }
  .swatches { display: flex; flex-wrap: wrap; gap: 3px; }
  .swatch {
    width: 18px; height: 18px; border-radius: 3px; border: 1px solid rgba(255,255,255,0.25);
    cursor: pointer;
  }
  .swatch.selected { outline: 2px solid #fff; outline-offset: 1px; }
  label.check { display: inline-flex; align-items: center; gap: 4px; cursor: pointer; }
  .prop-grid { display: grid; grid-template-columns: 64px 1fr; gap: 5px; align-items: center; }
  .prop-grid input[type="text"], .prop-grid input[type="number"], .prop-grid select { width: 100%; }
</style>
</head>
<body>
<div class="app">
  <div class="topbar">
    <span class="title" id="fileTitle">${escHtml(i18n.loading)}</span>
    <span class="meta-badge" id="dimBadge">\u2014</span>
    <span class="meta-badge" id="stateCountBadge">\u2014</span>
    <span class="spacer"></span>
    <button id="btnCopySnippet" title="${escHtml(i18n.copySnippetTip)}">${escHtml(i18n.copySnippet)}</button>
    <button id="btnImportPng" title="${escHtml(i18n.importPngTip)}">${escHtml(i18n.importPng)}</button>
    <button id="btnExportPng" title="${escHtml(i18n.exportPngTip)}">${escHtml(i18n.exportPng)}</button>
    <button id="btnSaveReload" class="primary" title="${escHtml(i18n.saveReloadTip)}">${escHtml(i18n.saveReload)}</button>
  </div>

  <div class="sidebar-left">
    <div class="pane-header">
      <input type="text" id="stateSearch" placeholder="${escHtml(i18n.filterPlaceholder)}" style="width:100%" />
      <div class="row">
        <button id="btnAddState">${escHtml(i18n.addState)}</button>
        <button id="btnDupState">${escHtml(i18n.dupState)}</button>
        <button id="btnDelState">${escHtml(i18n.delState)}</button>
        <button id="btnMoveUp" title="${escHtml(i18n.moveUp)}">\u2191</button>
        <button id="btnMoveDown" title="${escHtml(i18n.moveDown)}">\u2193</button>
      </div>
    </div>
    <div class="state-list" id="stateList"></div>
  </div>

  <div class="center">
    <div class="toolbar">
      <button data-tool="pencil" class="active" title="${escHtml(i18n.pencil)} (B)">${escHtml(i18n.pencil)}</button>
      <button data-tool="eraser" title="${escHtml(i18n.eraser)} (E)">${escHtml(i18n.eraser)}</button>
      <button data-tool="fill" title="${escHtml(i18n.fill)} (G)">${escHtml(i18n.fill)}</button>
      <button data-tool="dropper" title="${escHtml(i18n.dropper)} (I)">${escHtml(i18n.dropper)}</button>
      <button data-tool="line" title="${escHtml(i18n.line)} (L)">${escHtml(i18n.line)}</button>
      <button data-tool="rect" title="${escHtml(i18n.rect)} (R)">${escHtml(i18n.rect)}</button>
      <span class="sep"></span>
      <button id="btnUndo" title="${escHtml(i18n.undo)} (Ctrl+Z)">${escHtml(i18n.undo)}</button>
      <button id="btnRedo" title="${escHtml(i18n.redo)} (Ctrl+Y)">${escHtml(i18n.redo)}</button>
      <span class="sep"></span>
      <button id="btnMirrorX">${escHtml(i18n.mirrorX)}</button>
      <button id="btnMirrorY">${escHtml(i18n.mirrorY)}</button>
      <button id="btnGrid" class="active">${escHtml(i18n.grid)}</button>
      <button id="btnOnion">${escHtml(i18n.onion)}</button>
      <span class="sep"></span>
      <button id="btnFlipH">${escHtml(i18n.flipH)}</button>
      <button id="btnFlipV">${escHtml(i18n.flipV)}</button>
      <button id="btnRotCW">${escHtml(i18n.rotCW)}</button>
      <button id="btnClear">${escHtml(i18n.clear)}</button>
      <span class="sep"></span>
      <label style="display:inline-flex;align-items:center;gap:4px">
        ${escHtml(i18n.zoom)} <input type="range" id="zoomRange" min="1" max="28" value="10" style="width:76px" />
        <span id="zoomLabel">10\xD7</span>
      </label>
    </div>

    <div class="canvas-stage" id="canvasStage">
      <div class="board-wrap" id="boardWrap">
        <canvas id="onionCanvas"></canvas>
        <canvas id="mainCanvas"></canvas>
        <canvas id="overlayCanvas"></canvas>
        <div class="grid-overlay" id="gridOverlay"></div>
      </div>
    </div>

    <div class="filmstrip" id="filmstrip"></div>

    <div class="statusbar">
      <span id="cursorReadout">x:\u2014 y:\u2014</span>
      <span id="colorReadout">rgba(0,0,0,0)</span>
      <span id="slotReadout">slot:\u2014</span>
      <span class="spacer"></span>
      <span id="saveStatus">${escHtml(i18n.ready)}</span>
    </div>
  </div>

  <div class="sidebar-right">
    <div class="card">
      <div class="row" style="justify-content:space-between">
        <span class="card-title">${escHtml(i18n.animPreview)}</span>
        <button id="btnPlayPause">${escHtml(i18n.pause)}</button>
      </div>
      <div class="preview-box">
        <canvas id="previewCanvas"></canvas>
      </div>
      <div class="row" style="justify-content:space-between;font-size:11px;color:var(--muted)">
        <span id="animInfo">\u2014</span>
        <span id="dirInfo">\u2014</span>
      </div>
    </div>

    <div class="card">
      <div class="row" style="justify-content:space-between">
        <span class="card-title">${escHtml(i18n.direction)}</span>
        <select id="dirsSelect">
          <option value="1">${escHtml(i18n.dir1)}</option>
          <option value="4">${escHtml(i18n.dir4)}</option>
          <option value="8">${escHtml(i18n.dir8)}</option>
        </select>
      </div>
      <div class="compass" id="compass"></div>
    </div>

    <div class="card">
      <span class="card-title">${escHtml(i18n.stateProps)}</span>
      <div class="prop-grid">
        <span>${escHtml(i18n.name)}</span>
        <input type="text" id="propName" />
        <span>${escHtml(i18n.loop)}</span>
        <input type="number" id="propLoop" min="0" max="999" value="0" />
        <span>${escHtml(i18n.hotspot)}</span>
        <div class="row">
          <input type="number" id="propHotX" placeholder="x" style="width:52px" />
          <input type="number" id="propHotY" placeholder="y" style="width:52px" />
        </div>
      </div>
      <div class="row">
        <label class="check"><input type="checkbox" id="propRewind" /> ${escHtml(i18n.rewind)}</label>
        <label class="check"><input type="checkbox" id="propMovement" /> ${escHtml(i18n.movement)}</label>
      </div>
      <div class="row">
        <button id="btnAddFrame">${escHtml(i18n.addFrame)}</button>
        <button id="btnDupFrame">${escHtml(i18n.dupFrame)}</button>
        <button id="btnDelFrame">${escHtml(i18n.delFrame)}</button>
      </div>
    </div>

    <div class="card">
      <span class="card-title">${escHtml(i18n.colorPalette)}</span>
      <div class="row">
        <input type="color" id="colorPicker" value="#f59e0b" style="width:36px;height:26px;padding:1px" />
        <input type="text" id="colorHex" value="#f59e0b" style="width:76px;font-family:monospace" />
        <span style="font-size:11px">A:</span>
        <input type="range" id="alphaRange" min="0" max="255" value="255" style="width:62px" />
        <span id="alphaVal" style="font-size:11px;width:24px">255</span>
      </div>
      <div class="swatches" id="defaultPalette"></div>
      <span class="card-title" style="margin-top:4px">${escHtml(i18n.sheetColors)}</span>
      <div class="swatches" id="sheetPalette"></div>
    </div>
  </div>
</div>

<script nonce="${nonce}">
(function () {
  const I18N = ${i18nJson};
  function fmt(key, vars) {
    let s = I18N[key] || key;
    if (vars) {
      for (const [k, v] of Object.entries(vars)) s = s.replaceAll("{" + k + "}", String(v));
    }
    return s;
  }
  const vscode = acquireVsCodeApi();

  const DIR_META_1 = [{ label: I18N.dirS, byond: 2, idx: 0, cell: 4 }];
  const DIR_META_4 = [
    { label: I18N.dirN, byond: 1, idx: 1, cell: 1 },
    { label: I18N.dirW, byond: 8, idx: 3, cell: 3 },
    { label: I18N.dirS, byond: 2, idx: 0, cell: 4 },
    { label: I18N.dirE, byond: 4, idx: 2, cell: 5 }
  ];
  const DIR_META_8 = [
    { label: I18N.dirNW, byond: 9, idx: 7, cell: 0 },
    { label: I18N.dirN, byond: 1, idx: 1, cell: 1 },
    { label: I18N.dirNE, byond: 5, idx: 6, cell: 2 },
    { label: I18N.dirW, byond: 8, idx: 3, cell: 3 },
    { label: I18N.dirS, byond: 2, idx: 0, cell: 4 },
    { label: I18N.dirE, byond: 4, idx: 2, cell: 5 },
    { label: I18N.dirSW, byond: 10, idx: 5, cell: 6 },
    { label: I18N.dirSE, byond: 6, idx: 4, cell: 8 }
  ];

  const DEFAULT_PALETTE = [
    "#ffffff", "#cbd5e1", "#64748b", "#1e293b", "#000000",
    "#ef4444", "#f97316", "#f59e0b", "#eab308", "#84cc16",
    "#22c55e", "#14b8a6", "#06b6d4", "#3b82f6", "#6366f1",
    "#a855f7", "#ec4899", "#f43f5e", "#78350f", "#fde68a"
  ];

  let meta = null;
  let relPath = "";
  let sheetCanvas = document.createElement("canvas");
  let sheetCtx = sheetCanvas.getContext("2d", { willReadFrequently: true });
  let sheetImage = null; // ImageData of entire sprite sheet

  let selState = 0;
  let selDir = 0;
  let selFrame = 0;
  let tool = "pencil";
  let mirrorX = false;
  let mirrorY = false;
  let showGrid = true;
  let onionSkin = false;
  let zoom = 10;
  let playing = true;
  let animTimer = null;
  let animStep = 0;
  let colorRgba = [245, 158, 11, 255];

  const undoStack = [];
  const redoStack = [];
  let editSeq = 1;

  // DOM refs
  const fileTitle = document.getElementById("fileTitle");
  const dimBadge = document.getElementById("dimBadge");
  const stateCountBadge = document.getElementById("stateCountBadge");
  const stateSearch = document.getElementById("stateSearch");
  const stateList = document.getElementById("stateList");
  const mainCanvas = document.getElementById("mainCanvas");
  const mainCtx = mainCanvas.getContext("2d", { willReadFrequently: true });
  const onionCanvas = document.getElementById("onionCanvas");
  const onionCtx = onionCanvas.getContext("2d", { willReadFrequently: true });
  const overlayCanvas = document.getElementById("overlayCanvas");
  const overlayCtx = overlayCanvas.getContext("2d", { willReadFrequently: true });
  const gridOverlay = document.getElementById("gridOverlay");
  const previewCanvas = document.getElementById("previewCanvas");
  const previewCtx = previewCanvas.getContext("2d", { willReadFrequently: true });
  const filmstrip = document.getElementById("filmstrip");
  const compass = document.getElementById("compass");
  const dirsSelect = document.getElementById("dirsSelect");
  const propName = document.getElementById("propName");
  const propLoop = document.getElementById("propLoop");
  const propHotX = document.getElementById("propHotX");
  const propHotY = document.getElementById("propHotY");
  const propRewind = document.getElementById("propRewind");
  const propMovement = document.getElementById("propMovement");
  const zoomRange = document.getElementById("zoomRange");
  const zoomLabel = document.getElementById("zoomLabel");
  const colorPicker = document.getElementById("colorPicker");
  const colorHex = document.getElementById("colorHex");
  const alphaRange = document.getElementById("alphaRange");
  const alphaVal = document.getElementById("alphaVal");
  const cursorReadout = document.getElementById("cursorReadout");
  const colorReadout = document.getElementById("colorReadout");
  const slotReadout = document.getElementById("slotReadout");
  const saveStatus = document.getElementById("saveStatus");
  const animInfo = document.getElementById("animInfo");
  const dirInfo = document.getElementById("dirInfo");
  const btnPlayPause = document.getElementById("btnPlayPause");

  function activeState() {
    if (!meta || !meta.states.length) return null;
    selState = Math.max(0, Math.min(selState, meta.states.length - 1));
    return meta.states[selState];
  }

  function slotIndex(st, dirIdx, frameIdx) {
    return st.first_slot + frameIdx * st.dirs + dirIdx;
  }

  function slotRect(slot) {
    const cols = Math.max(1, meta.cols);
    return {
      x: (slot % cols) * meta.width,
      y: Math.floor(slot / cols) * meta.height,
      w: meta.width,
      h: meta.height
    };
  }

  function readCell(slot) {
    const r = slotRect(slot);
    const out = new Uint8ClampedArray(r.w * r.h * 4);
    const sw = sheetImage.width;
    const sh = sheetImage.height;
    const src = sheetImage.data;
    for (let y = 0; y < r.h; y++) {
      const sy = r.y + y;
      if (sy >= sh) continue;
      for (let x = 0; x < r.w; x++) {
        const sx = r.x + x;
        if (sx >= sw) continue;
        const si = (sy * sw + sx) * 4;
        const di = (y * r.w + x) * 4;
        out[di] = src[si];
        out[di + 1] = src[si + 1];
        out[di + 2] = src[si + 2];
        out[di + 3] = src[si + 3];
      }
    }
    return new ImageData(out, r.w, r.h);
  }

  function writeCell(slot, cell) {
    const r = slotRect(slot);
    const sw = sheetImage.width;
    const sh = sheetImage.height;
    const dst = sheetImage.data;
    for (let y = 0; y < r.h; y++) {
      const sy = r.y + y;
      if (sy >= sh) continue;
      for (let x = 0; x < r.w; x++) {
        const sx = r.x + x;
        if (sx >= sw) continue;
        const di = (sy * sw + sx) * 4;
        const si = (y * r.w + x) * 4;
        dst[di] = cell.data[si];
        dst[di + 1] = cell.data[si + 1];
        dst[di + 2] = cell.data[si + 2];
        dst[di + 3] = cell.data[si + 3];
      }
    }
  }

  function cloneSnapshot() {
    return {
      meta: JSON.parse(JSON.stringify(meta)),
      pixels: new Uint8ClampedArray(sheetImage.data),
      sw: sheetImage.width,
      sh: sheetImage.height,
      selState, selDir, selFrame
    };
  }

  function restoreSnapshot(snap) {
    meta = JSON.parse(JSON.stringify(snap.meta));
    sheetImage = new ImageData(new Uint8ClampedArray(snap.pixels), snap.sw, snap.sh);
    sheetCanvas.width = snap.sw;
    sheetCanvas.height = snap.sh;
    sheetCtx.putImageData(sheetImage, 0, 0);
    selState = snap.selState;
    selDir = snap.selDir;
    selFrame = snap.selFrame;
    renderAll();
  }

  function exportPayload() {
    sheetCanvas.width = sheetImage.width;
    sheetCanvas.height = sheetImage.height;
    sheetCtx.putImageData(sheetImage, 0, 0);
    const dataUrl = sheetCanvas.toDataURL("image/png");
    return {
      width: meta.width,
      height: meta.height,
      states: meta.states,
      png_base64: dataUrl
    };
  }

  function commitEdit(label, beforeSnap) {
    undoStack.push(beforeSnap);
    if (undoStack.length > 40) undoStack.shift();
    redoStack.length = 0;
    const editId = editSeq++;
    saveStatus.textContent = fmt("unsaved");
    vscode.postMessage({
      type: "edited",
      editId,
      label,
      payload: exportPayload()
    });
    updateUndoButtons();
  }

  function performUndo() {
    if (!undoStack.length) return;
    const prev = undoStack.pop();
    redoStack.push(cloneSnapshot());
    restoreSnapshot(prev);
    updateUndoButtons();
  }

  function performRedo() {
    if (!redoStack.length) return;
    const next = redoStack.pop();
    undoStack.push(cloneSnapshot());
    restoreSnapshot(next);
    updateUndoButtons();
  }

  function updateUndoButtons() {
    document.getElementById("btnUndo").disabled = undoStack.length === 0;
    document.getElementById("btnRedo").disabled = redoStack.length === 0;
  }

  function repackSheet(newStates, slotCellMap) {
    let cursor = 0;
    for (const st of newStates) {
      st.first_slot = cursor;
      cursor += st.dirs * st.frames;
    }
    const totalSlots = Math.max(1, cursor);
    const cols = Math.max(1, Math.ceil(Math.sqrt(totalSlots)));
    const rows = Math.max(1, Math.ceil(totalSlots / cols));
    const sw = cols * meta.width;
    const sh = rows * meta.height;
    meta.cols = cols;
    meta.rows = rows;
    meta.sheet_width = sw;
    meta.sheet_height = sh;
    meta.states = newStates;
    sheetImage = new ImageData(new Uint8ClampedArray(sw * sh * 4), sw, sh);
    sheetCanvas.width = sw;
    sheetCanvas.height = sh;
    for (const [slot, cell] of slotCellMap.entries()) {
      if (cell) writeCell(slot, cell);
    }
    sheetCtx.putImageData(sheetImage, 0, 0);
  }

  function captureAllStateCells() {
    const map = new Map();
    for (let si = 0; si < meta.states.length; si++) {
      const st = meta.states[si];
      const cells = [];
      for (let f = 0; f < st.frames; f++) {
        for (let d = 0; d < st.dirs; d++) {
          cells.push({ f, d, cell: readCell(slotIndex(st, d, f)) });
        }
      }
      map.set(si, cells);
    }
    return map;
  }

  function applyRepackFromStateCells(newStates, cellsByNewIdx) {
    const slotMap = new Map();
    let cursor = 0;
    for (let i = 0; i < newStates.length; i++) {
      const st = newStates[i];
      st.first_slot = cursor;
      const entries = cellsByNewIdx.get(i) || [];
      for (const e of entries) {
        if (e.f < st.frames && e.d < st.dirs) {
          slotMap.set(cursor + e.f * st.dirs + e.d, e.cell);
        }
      }
      cursor += st.dirs * st.frames;
    }
    repackSheet(newStates, slotMap);
  }

  function rgbaToHex(r, g, b) {
    return "#" + [r, g, b].map(v => v.toString(16).padStart(2, "0")).join("");
  }

  function setColor(r, g, b, a = 255) {
    colorRgba = [r, g, b, a];
    const h = rgbaToHex(r, g, b);
    colorPicker.value = h;
    colorHex.value = h;
    alphaRange.value = String(a);
    alphaVal.textContent = String(a);
  }

  function renderPalette() {
    const defEl = document.getElementById("defaultPalette");
    defEl.innerHTML = "";
    for (const hex of DEFAULT_PALETTE) {
      const sw = document.createElement("div");
      sw.className = "swatch";
      sw.style.background = hex;
      sw.title = hex;
      sw.onclick = () => {
        setColor(parseInt(hex.slice(1,3),16), parseInt(hex.slice(3,5),16), parseInt(hex.slice(5,7),16), Number(alphaRange.value));
      };
      defEl.appendChild(sw);
    }

    const sheetEl = document.getElementById("sheetPalette");
    sheetEl.innerHTML = "";
    if (!sheetImage) return;
    const counts = new Map();
    const d = sheetImage.data;
    const step = d.length > 262144 ? 16 : 4;
    for (let i = 0; i < d.length; i += step) {
      if (d[i + 3] < 16) continue;
      const key = (d[i] << 16) | (d[i + 1] << 8) | d[i + 2];
      counts.set(key, (counts.get(key) || 0) + 1);
    }
    const sorted = Array.from(counts.entries()).sort((a, b) => b[1] - a[1]).slice(0, 24);
    for (const [key] of sorted) {
      const r = (key >> 16) & 255, g = (key >> 8) & 255, b = key & 255;
      const hex = rgbaToHex(r, g, b);
      const sw = document.createElement("div");
      sw.className = "swatch";
      sw.style.background = hex;
      sw.title = hex;
      sw.onclick = () => setColor(r, g, b, 255);
      sheetEl.appendChild(sw);
    }
  }

  function renderStateList() {
    stateList.innerHTML = "";
    if (!meta) return;
    const q = stateSearch.value.trim().toLowerCase();
    dimBadge.textContent = fmt("sheetDims", { w: meta.width, h: meta.height, sw: meta.sheet_width, sh: meta.sheet_height });
    stateCountBadge.textContent = fmt("stateCount", { count: meta.states.length });

    meta.states.forEach((st, idx) => {
      if (q && !st.name.toLowerCase().includes(q)) return;
      const row = document.createElement("div");
      row.className = "state-item" + (idx === selState ? " selected" : "");
      const thumb = document.createElement("canvas");
      thumb.className = "state-thumb";
      thumb.width = meta.width;
      thumb.height = meta.height;
      const tctx = thumb.getContext("2d");
      tctx.putImageData(readCell(st.first_slot), 0, 0);

      const info = document.createElement("div");
      info.className = "state-info";
      const nm = document.createElement("div");
      nm.className = "state-name";
      nm.textContent = st.name || fmt("defaultEmptyState");
      const sub = document.createElement("div");
      sub.className = "state-sub";
      const flags = [];
      flags.push(st.dirs + "D");
      flags.push(st.frames + "F");
      if (st.rewind) flags.push("rewind");
      if (st.movement) flags.push("move");
      sub.textContent = flags.join(" \xB7 ");
      info.appendChild(nm);
      info.appendChild(sub);

      row.appendChild(thumb);
      row.appendChild(info);
      row.onclick = () => {
        selState = idx;
        selDir = 0;
        selFrame = 0;
        renderAll();
      };
      stateList.appendChild(row);
    });
  }

  function renderCanvas() {
    const st = activeState();
    if (!st) return;
    selDir = Math.max(0, Math.min(selDir, st.dirs - 1));
    selFrame = Math.max(0, Math.min(selFrame, st.frames - 1));

    const w = meta.width, h = meta.height;
    mainCanvas.width = w; mainCanvas.height = h;
    onionCanvas.width = w; onionCanvas.height = h;
    overlayCanvas.width = w; overlayCanvas.height = h;

    const cssW = w * zoom, cssH = h * zoom;
    for (const c of [mainCanvas, onionCanvas, overlayCanvas]) {
      c.style.width = cssW + "px";
      c.style.height = cssH + "px";
    }
    gridOverlay.style.display = (showGrid && zoom >= 4) ? "block" : "none";
    gridOverlay.style.backgroundSize = zoom + "px " + zoom + "px";

    const slot = slotIndex(st, selDir, selFrame);
    mainCtx.putImageData(readCell(slot), 0, 0);
    onionCtx.clearRect(0, 0, w, h);
    if (onionSkin && selFrame > 0) {
      onionCtx.putImageData(readCell(slotIndex(st, selDir, selFrame - 1)), 0, 0);
    }
    overlayCtx.clearRect(0, 0, w, h);
    slotReadout.textContent = "slot:" + slot + " (state:" + (st.name || '""') + " d:" + selDir + " f:" + (selFrame + 1) + "/" + st.frames + ")";
  }

  function renderFilmstrip() {
    filmstrip.innerHTML = "";
    const st = activeState();
    if (!st) return;
    for (let f = 0; f < st.frames; f++) {
      const card = document.createElement("div");
      card.className = "frame-card" + (f === selFrame ? " selected" : "");
      const c = document.createElement("canvas");
      c.width = meta.width; c.height = meta.height;
      c.getContext("2d").putImageData(readCell(slotIndex(st, selDir, f)), 0, 0);
      const delayIn = document.createElement("input");
      delayIn.type = "number";
      delayIn.step = "0.5";
      delayIn.min = "0.1";
      delayIn.className = "frame-delay";
      delayIn.title = fmt("delayTip");
      delayIn.value = String((st.delays && st.delays[f] > 0) ? st.delays[f] : 1);
      delayIn.onclick = (e) => e.stopPropagation();
      delayIn.onchange = () => {
        const before = cloneSnapshot();
        const v = Math.max(0.1, Number(delayIn.value) || 1);
        while (st.delays.length < st.frames) st.delays.push(1);
        st.delays[f] = v;
        commitEdit("Change frame delay", before);
        restartAnim();
      };
      card.appendChild(c);
      card.appendChild(delayIn);
      card.onclick = () => {
        selFrame = f;
        renderCanvas();
        renderFilmstrip();
      };
      filmstrip.appendChild(card);
    }
  }

  function renderCompassAndProps() {
    const st = activeState();
    if (!st) return;
    dirsSelect.value = String(st.dirs);
    propName.value = st.name;
    propLoop.value = String(st.loop_count || 0);
    propRewind.checked = Boolean(st.rewind);
    propMovement.checked = Boolean(st.movement);
    propHotX.value = st.hotspot ? String(st.hotspot[0]) : "";
    propHotY.value = st.hotspot ? String(st.hotspot[1]) : "";

    compass.innerHTML = "";
    const list = st.dirs === 8 ? DIR_META_8 : st.dirs === 4 ? DIR_META_4 : DIR_META_1;
    const byCell = new Map(list.map(d => [d.cell, d]));
    for (let cell = 0; cell < 9; cell++) {
      const info = byCell.get(cell);
      if (!info) {
        const empty = document.createElement("div");
        compass.appendChild(empty);
        continue;
      }
      const b = document.createElement("button");
      b.textContent = info.label;
      if (info.idx === selDir) b.className = "active";
      b.onclick = () => {
        selDir = info.idx;
        renderCanvas();
        renderFilmstrip();
        renderCompassAndProps();
        restartAnim();
      };
      compass.appendChild(b);
    }
    const curDirInfo = list.find(d => d.idx === selDir) || list[0];
    dirInfo.textContent = fmt("dirLabel", { label: curDirInfo.label, byond: curDirInfo.byond });
  }

  function restartAnim() {
    if (animTimer) { clearTimeout(animTimer); animTimer = null; }
    const st = activeState();
    if (!st) return;
    previewCanvas.width = meta.width;
    previewCanvas.height = meta.height;
    const pScale = Math.max(1, Math.min(4, Math.floor(72 / Math.max(meta.width, meta.height))));
    previewCanvas.style.width = (meta.width * pScale) + "px";
    previewCanvas.style.height = (meta.height * pScale) + "px";

    const order = Array.from({ length: st.frames }, (_, i) => i);
    if (st.rewind && st.frames > 2) {
      for (let i = st.frames - 2; i >= 1; i--) order.push(i);
    }
    animStep = 0;

    const tick = () => {
      const curSt = activeState();
      if (!curSt) return;
      const frame = order[animStep % order.length];
      previewCtx.putImageData(readCell(slotIndex(curSt, selDir, frame)), 0, 0);
      animInfo.textContent = fmt("frameLabel", { cur: frame + 1, total: curSt.frames });
      if (playing && order.length > 1) {
        const delayDs = (curSt.delays && curSt.delays[frame] > 0) ? curSt.delays[frame] : 1;
        animStep = (animStep + 1) % order.length;
        animTimer = setTimeout(tick, Math.max(30, delayDs * 100));
      }
    };
    tick();
  }

  function renderAll() {
    renderStateList();
    renderCanvas();
    renderFilmstrip();
    renderCompassAndProps();
    renderPalette();
    restartAnim();
    updateUndoButtons();
  }

  // ---- Pixel Painting Helpers ----
  function bresenham(x0, y0, x1, y1) {
    const pts = [];
    let dx = Math.abs(x1 - x0), dy = -Math.abs(y1 - y0);
    let sx = Math.sign(x1 - x0), sy = Math.sign(y1 - y0);
    let err = dx + dy;
    for (;;) {
      pts.push([x0, y0]);
      if (x0 === x1 && y0 === y1) return pts;
      const e2 = err * 2;
      if (e2 >= dy) { err += dy; x0 += sx; }
      if (e2 <= dx) { err += dx; y0 += sy; }
    }
  }

  function setPixel(cell, x, y, rgba) {
    if (x < 0 || y < 0 || x >= cell.width || y >= cell.height) return;
    const i = (y * cell.width + x) * 4;
    cell.data[i] = rgba[0];
    cell.data[i + 1] = rgba[1];
    cell.data[i + 2] = rgba[2];
    cell.data[i + 3] = rgba[3];
  }

  function plotMirrored(cell, x, y, rgba) {
    setPixel(cell, x, y, rgba);
    if (mirrorX) setPixel(cell, cell.width - 1 - x, y, rgba);
    if (mirrorY) setPixel(cell, x, cell.height - 1 - y, rgba);
    if (mirrorX && mirrorY) setPixel(cell, cell.width - 1 - x, cell.height - 1 - y, rgba);
  }

  function floodFill(cell, sx, sy, rgba) {
    const w = cell.width, h = cell.height, d = cell.data;
    if (sx < 0 || sy < 0 || sx >= w || sy >= h) return false;
    const si = (sy * w + sx) * 4;
    const target = [d[si], d[si + 1], d[si + 2], d[si + 3]];
    if (target[0] === rgba[0] && target[1] === rgba[1] && target[2] === rgba[2] && target[3] === rgba[3]) return false;
    const stack = [sy * w + sx];
    d[si] = rgba[0]; d[si + 1] = rgba[1]; d[si + 2] = rgba[2]; d[si + 3] = rgba[3];
    const visit = (idx) => {
      const p = idx * 4;
      if (d[p] === target[0] && d[p + 1] === target[1] && d[p + 2] === target[2] && d[p + 3] === target[3]) {
        d[p] = rgba[0]; d[p + 1] = rgba[1]; d[p + 2] = rgba[2]; d[p + 3] = rgba[3];
        stack.push(idx);
      }
    };
    while (stack.length) {
      const idx = stack.pop();
      const x = idx % w, y = Math.floor(idx / w);
      if (x > 0) visit(idx - 1);
      if (x < w - 1) visit(idx + 1);
      if (y > 0) visit(idx - w);
      if (y < h - 1) visit(idx + w);
    }
    return true;
  }

  function eventToPixel(e) {
    const rect = mainCanvas.getBoundingClientRect();
    const x = Math.floor(((e.clientX - rect.left) / rect.width) * meta.width);
    const y = Math.floor(((e.clientY - rect.top) / rect.height) * meta.height);
    return {
      x: Math.max(0, Math.min(meta.width - 1, x)),
      y: Math.max(0, Math.min(meta.height - 1, y))
    };
  }

  let drawing = null; // { before, startX, startY, lastX, lastY, cell }

  mainCanvas.addEventListener("contextmenu", (e) => e.preventDefault());

  mainCanvas.addEventListener("pointerdown", (e) => {
    const st = activeState();
    if (!st) return;
    const { x, y } = eventToPixel(e);
    const slot = slotIndex(st, selDir, selFrame);
    const cell = readCell(slot);

    // Right click or dropper picks color
    if (e.button === 2 || tool === "dropper") {
      const i = (y * cell.width + x) * 4;
      setColor(cell.data[i], cell.data[i + 1], cell.data[i + 2], cell.data[i + 3]);
      return;
    }

    const before = cloneSnapshot();
    if (tool === "fill") {
      if (floodFill(cell, x, y, colorRgba)) {
        writeCell(slot, cell);
        commitEdit("Flood fill", before);
        renderAll();
      }
      return;
    }

    mainCanvas.setPointerCapture(e.pointerId);
    drawing = { before, startX: x, startY: y, lastX: x, lastY: y, cell, slot };
    if (tool === "pencil" || tool === "eraser") {
      const rgba = tool === "eraser" ? [0, 0, 0, 0] : colorRgba;
      plotMirrored(cell, x, y, rgba);
      mainCtx.putImageData(cell, 0, 0);
    }
  });

  mainCanvas.addEventListener("pointermove", (e) => {
    const st = activeState();
    if (!st) return;
    const { x, y } = eventToPixel(e);
    const curCell = drawing ? drawing.cell : readCell(slotIndex(st, selDir, selFrame));
    const idx = (y * curCell.width + x) * 4;
    cursorReadout.textContent = "x:" + x + " y:" + y;
    colorReadout.textContent = "rgba(" + curCell.data[idx] + "," + curCell.data[idx + 1] + "," + curCell.data[idx + 2] + "," + curCell.data[idx + 3] + ")";

    if (!drawing) {
      overlayCtx.clearRect(0, 0, meta.width, meta.height);
      overlayCtx.fillStyle = "rgba(255,255,255,0.28)";
      overlayCtx.fillRect(x, y, 1, 1);
      return;
    }

    if (tool === "pencil" || tool === "eraser") {
      const rgba = tool === "eraser" ? [0, 0, 0, 0] : colorRgba;
      for (const [px, py] of bresenham(drawing.lastX, drawing.lastY, x, y)) {
        plotMirrored(drawing.cell, px, py, rgba);
      }
      drawing.lastX = x;
      drawing.lastY = y;
      mainCtx.putImageData(drawing.cell, 0, 0);
    } else if (tool === "line" || tool === "rect") {
      overlayCtx.clearRect(0, 0, meta.width, meta.height);
      const preview = new ImageData(new Uint8ClampedArray(meta.width * meta.height * 4), meta.width, meta.height);
      if (tool === "line") {
        for (const [px, py] of bresenham(drawing.startX, drawing.startY, x, y)) {
          plotMirrored(preview, px, py, colorRgba);
        }
      } else {
        const minX = Math.min(drawing.startX, x), maxX = Math.max(drawing.startX, x);
        const minY = Math.min(drawing.startY, y), maxY = Math.max(drawing.startY, y);
        for (let px = minX; px <= maxX; px++) {
          plotMirrored(preview, px, minY, colorRgba);
          plotMirrored(preview, px, maxY, colorRgba);
        }
        for (let py = minY; py <= maxY; py++) {
          plotMirrored(preview, minX, py, colorRgba);
          plotMirrored(preview, maxX, py, colorRgba);
        }
      }
      overlayCtx.putImageData(preview, 0, 0);
    }
  });

  mainCanvas.addEventListener("pointerup", (e) => {
    if (!drawing) return;
    const { x, y } = eventToPixel(e);
    if (tool === "line") {
      for (const [px, py] of bresenham(drawing.startX, drawing.startY, x, y)) {
        plotMirrored(drawing.cell, px, py, colorRgba);
      }
    } else if (tool === "rect") {
      const minX = Math.min(drawing.startX, x), maxX = Math.max(drawing.startX, x);
      const minY = Math.min(drawing.startY, y), maxY = Math.max(drawing.startY, y);
      for (let px = minX; px <= maxX; px++) {
        plotMirrored(drawing.cell, px, minY, colorRgba);
        plotMirrored(drawing.cell, px, maxY, colorRgba);
      }
      for (let py = minY; py <= maxY; py++) {
        plotMirrored(drawing.cell, minX, py, colorRgba);
        plotMirrored(drawing.cell, maxX, py, colorRgba);
      }
    }
    writeCell(drawing.slot, drawing.cell);
    commitEdit("Draw " + tool, drawing.before);
    drawing = null;
    overlayCtx.clearRect(0, 0, meta.width, meta.height);
    renderStateList();
    renderCanvas();
    renderFilmstrip();
    renderPalette();
    restartAnim();
  });

  // Wheel zoom on canvas stage
  document.getElementById("canvasStage").addEventListener("wheel", (e) => {
    if (e.ctrlKey || Math.abs(e.deltaY) > 0) {
      e.preventDefault();
      zoom = Math.max(1, Math.min(28, zoom + (e.deltaY < 0 ? 1 : -1)));
      zoomRange.value = String(zoom);
      zoomLabel.textContent = zoom + "\xD7";
      renderCanvas();
    }
  }, { passive: false });

  // Toolbar bindings
  function selectTool(t) {
    tool = t;
    document.querySelectorAll("[data-tool]").forEach((btn) => {
      btn.classList.toggle("active", btn.getAttribute("data-tool") === t);
    });
  }
  document.querySelectorAll("[data-tool]").forEach((btn) => {
    btn.addEventListener("click", () => selectTool(btn.getAttribute("data-tool")));
  });

  document.getElementById("btnUndo").onclick = performUndo;
  document.getElementById("btnRedo").onclick = performRedo;
  document.getElementById("btnMirrorX").onclick = (e) => {
    mirrorX = !mirrorX; e.currentTarget.classList.toggle("active", mirrorX);
  };
  document.getElementById("btnMirrorY").onclick = (e) => {
    mirrorY = !mirrorY; e.currentTarget.classList.toggle("active", mirrorY);
  };
  document.getElementById("btnGrid").onclick = (e) => {
    showGrid = !showGrid; e.currentTarget.classList.toggle("active", showGrid); renderCanvas();
  };
  document.getElementById("btnOnion").onclick = (e) => {
    onionSkin = !onionSkin; e.currentTarget.classList.toggle("active", onionSkin); renderCanvas();
  };

  function transformCurrentCell(label, fn) {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const slot = slotIndex(st, selDir, selFrame);
    const cell = readCell(slot);
    const out = fn(cell);
    writeCell(slot, out);
    commitEdit(label, before);
    renderAll();
  }

  document.getElementById("btnFlipH").onclick = () => transformCurrentCell("Flip H", (c) => {
    const out = new ImageData(c.width, c.height);
    for (let y = 0; y < c.height; y++)
      for (let x = 0; x < c.width; x++) {
        const s = (y * c.width + (c.width - 1 - x)) * 4, d = (y * c.width + x) * 4;
        out.data.set(c.data.subarray(s, s + 4), d);
      }
    return out;
  });
  document.getElementById("btnFlipV").onclick = () => transformCurrentCell("Flip V", (c) => {
    const out = new ImageData(c.width, c.height);
    for (let y = 0; y < c.height; y++)
      for (let x = 0; x < c.width; x++) {
        const s = ((c.height - 1 - y) * c.width + x) * 4, d = (y * c.width + x) * 4;
        out.data.set(c.data.subarray(s, s + 4), d);
      }
    return out;
  });
  document.getElementById("btnRotCW").onclick = () => transformCurrentCell("Rotate 90\xB0 CW", (c) => {
    const out = new ImageData(c.width, c.height);
    for (let y = 0; y < c.height; y++)
      for (let x = 0; x < c.width; x++) {
        const nx = c.height - 1 - y, ny = x;
        if (nx >= 0 && nx < c.width && ny >= 0 && ny < c.height) {
          const s = (y * c.width + x) * 4, d = (ny * c.width + nx) * 4;
          out.data.set(c.data.subarray(s, s + 4), d);
        }
      }
    return out;
  });
  document.getElementById("btnClear").onclick = () => transformCurrentCell("Clear frame", (c) => new ImageData(c.width, c.height));

  zoomRange.oninput = () => {
    zoom = Number(zoomRange.value);
    zoomLabel.textContent = zoom + "\xD7";
    renderCanvas();
  };

  colorPicker.oninput = () => {
    const h = colorPicker.value;
    setColor(parseInt(h.slice(1,3),16), parseInt(h.slice(3,5),16), parseInt(h.slice(5,7),16), Number(alphaRange.value));
  };
  colorHex.onchange = () => {
    const m = /^#?([0-9a-fA-F]{6})$/.exec(colorHex.value.trim());
    if (m) {
      const h = "#" + m[1].toLowerCase();
      setColor(parseInt(h.slice(1,3),16), parseInt(h.slice(3,5),16), parseInt(h.slice(5,7),16), Number(alphaRange.value));
    }
  };
  alphaRange.oninput = () => {
    colorRgba[3] = Number(alphaRange.value);
    alphaVal.textContent = alphaRange.value;
  };

  btnPlayPause.onclick = () => {
    playing = !playing;
    btnPlayPause.textContent = playing ? fmt("pause") : fmt("play");
    restartAnim();
  };

  stateSearch.oninput = renderStateList;

  // State CRUD
  document.getElementById("btnAddState").onclick = () => {
    if (!meta) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const baseName = "state_" + (newStates.length + 1);
    newStates.push({
      name: baseName, dirs: 1, frames: 1, delays: [1],
      rewind: false, loop_count: 0, movement: false, hotspot: null, first_slot: 0
    });
    applyRepackFromStateCells(newStates, cellsMap);
    selState = newStates.length - 1; selDir = 0; selFrame = 0;
    commitEdit("Add icon state", before);
    renderAll();
  };

  document.getElementById("btnDupState").onclick = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const dup = JSON.parse(JSON.stringify(st));
    dup.name = (st.name || "state") + "_copy";
    const insertIdx = selState + 1;
    newStates.splice(insertIdx, 0, dup);
    const shifted = new Map();
    for (let i = 0; i < newStates.length; i++) {
      if (i < insertIdx) shifted.set(i, cellsMap.get(i));
      else if (i === insertIdx) shifted.set(i, cellsMap.get(selState));
      else shifted.set(i, cellsMap.get(i - 1));
    }
    applyRepackFromStateCells(newStates, shifted);
    selState = insertIdx;
    commitEdit("Duplicate icon state", before);
    renderAll();
  };

  document.getElementById("btnDelState").onclick = () => {
    if (!meta || meta.states.length <= 1) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    newStates.splice(selState, 1);
    const shifted = new Map();
    for (let i = 0; i < newStates.length; i++) {
      shifted.set(i, cellsMap.get(i < selState ? i : i + 1));
    }
    applyRepackFromStateCells(newStates, shifted);
    selState = Math.min(selState, newStates.length - 1);
    selDir = 0; selFrame = 0;
    commitEdit("Delete icon state", before);
    renderAll();
  };

  function moveState(delta) {
    if (!meta) return;
    const target = selState + delta;
    if (target < 0 || target >= meta.states.length) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const tmp = newStates[selState]; newStates[selState] = newStates[target]; newStates[target] = tmp;
    const swapped = new Map(cellsMap);
    swapped.set(selState, cellsMap.get(target));
    swapped.set(target, cellsMap.get(selState));
    applyRepackFromStateCells(newStates, swapped);
    selState = target;
    commitEdit("Reorder icon state", before);
    renderAll();
  }
  document.getElementById("btnMoveUp").onclick = () => moveState(-1);
  document.getElementById("btnMoveDown").onclick = () => moveState(1);

  dirsSelect.onchange = () => {
    const st = activeState();
    if (!st) return;
    const newDirs = Number(dirsSelect.value);
    if (newDirs === st.dirs) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    newStates[selState].dirs = newDirs;
    applyRepackFromStateCells(newStates, cellsMap);
    selDir = Math.min(selDir, newDirs - 1);
    commitEdit("Change dirs to " + newDirs, before);
    renderAll();
  };

  propName.onchange = () => {
    const st = activeState();
    if (!st || st.name === propName.value) return;
    const before = cloneSnapshot();
    st.name = propName.value;
    commitEdit("Rename state", before);
    renderStateList();
  };
  propLoop.onchange = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    st.loop_count = Math.max(0, Number(propLoop.value) || 0);
    commitEdit("Change loop", before);
  };
  propRewind.onchange = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    st.rewind = propRewind.checked;
    commitEdit("Toggle rewind", before);
    renderStateList();
    restartAnim();
  };
  propMovement.onchange = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    st.movement = propMovement.checked;
    commitEdit("Toggle movement", before);
    renderStateList();
  };
  function updateHotspot() {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const hx = propHotX.value.trim(), hy = propHotY.value.trim();
    st.hotspot = (hx !== "" && hy !== "") ? [Math.max(1, Number(hx) || 1), Math.max(1, Number(hy) || 1)] : null;
    commitEdit("Update hotspot", before);
  }
  propHotX.onchange = updateHotspot;
  propHotY.onchange = updateHotspot;

  // Frame CRUD
  document.getElementById("btnAddFrame").onclick = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const targetSt = newStates[selState];
    targetSt.frames += 1;
    while (targetSt.delays.length < targetSt.frames) targetSt.delays.push(1);
    applyRepackFromStateCells(newStates, cellsMap);
    selFrame = targetSt.frames - 1;
    commitEdit("Add frame", before);
    renderAll();
  };

  document.getElementById("btnDupFrame").onclick = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const targetSt = newStates[selState];
    const newFrameIdx = targetSt.frames;
    targetSt.frames += 1;
    targetSt.delays.push((targetSt.delays[selFrame] > 0) ? targetSt.delays[selFrame] : 1);
    const entries = (cellsMap.get(selState) || []).slice();
    for (let d = 0; d < targetSt.dirs; d++) {
      const src = readCell(slotIndex(st, d, selFrame));
      entries.push({ f: newFrameIdx, d, cell: new ImageData(new Uint8ClampedArray(src.data), src.width, src.height) });
    }
    cellsMap.set(selState, entries);
    applyRepackFromStateCells(newStates, cellsMap);
    selFrame = newFrameIdx;
    commitEdit("Duplicate frame", before);
    renderAll();
  };

  document.getElementById("btnDelFrame").onclick = () => {
    const st = activeState();
    if (!st || st.frames <= 1) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const targetSt = newStates[selState];
    targetSt.frames -= 1;
    targetSt.delays.splice(selFrame, 1);
    const filtered = (cellsMap.get(selState) || [])
      .filter(e => e.f !== selFrame)
      .map(e => ({ f: e.f > selFrame ? e.f - 1 : e.f, d: e.d, cell: e.cell }));
    cellsMap.set(selState, filtered);
    applyRepackFromStateCells(newStates, cellsMap);
    selFrame = Math.min(selFrame, targetSt.frames - 1);
    commitEdit("Delete frame", before);
    renderAll();
  };

  // Topbar actions
  document.getElementById("btnCopySnippet").onclick = () => {
    const st = activeState();
    vscode.postMessage({ type: "copySnippet", stateName: st ? st.name : "" });
  };
  document.getElementById("btnImportPng").onclick = () => {
    vscode.postMessage({ type: "importPngRequest" });
  };
  document.getElementById("btnExportPng").onclick = () => {
    const st = activeState();
    if (!st) return;
    const c = document.createElement("canvas");
    c.width = meta.width; c.height = meta.height;
    c.getContext("2d").putImageData(readCell(slotIndex(st, selDir, selFrame)), 0, 0);
    vscode.postMessage({
      type: "exportPngRequest",
      pngBase64: c.toDataURL("image/png"),
      suggestedName: (st.name || "sprite").replace(/[^A-Za-z0-9_-]/g, "_") + ".png"
    });
  };
  document.getElementById("btnSaveReload").onclick = () => {
    if (!meta) return;
    saveStatus.textContent = fmt("savingReload");
    vscode.postMessage({ type: "saveAndHotReload", payload: exportPayload() });
  };

  // Keyboard shortcuts
  window.addEventListener("keydown", (e) => {
    const tag = (e.target && e.target.tagName) || "";
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "z") {
      e.preventDefault();
      if (e.shiftKey) performRedo(); else performUndo();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "y") {
      e.preventDefault();
      performRedo();
      return;
    }
    switch (e.key.toLowerCase()) {
      case "b": selectTool("pencil"); break;
      case "e": selectTool("eraser"); break;
      case "g": selectTool("fill"); break;
      case "i": selectTool("dropper"); break;
      case "l": selectTool("line"); break;
      case "r": selectTool("rect"); break;
      case " ":
        e.preventDefault();
        playing = !playing;
        btnPlayPause.textContent = playing ? fmt("pause") : fmt("play");
        restartAnim();
        break;
    }
  });

  // Messages from extension host
  window.addEventListener("message", async (event) => {
    const msg = event.data;
    if (!msg) return;
    switch (msg.type) {
      case "init": {
        meta = msg.meta;
        relPath = msg.relPath || msg.filePath || "";
        fileTitle.textContent = relPath;
        const img = new Image();
        img.src = "data:image/png;base64," + msg.pngBase64;
        await img.decode();
        sheetCanvas.width = img.naturalWidth;
        sheetCanvas.height = img.naturalHeight;
        sheetCtx.clearRect(0, 0, sheetCanvas.width, sheetCanvas.height);
        sheetCtx.drawImage(img, 0, 0);
        sheetImage = sheetCtx.getImageData(0, 0, sheetCanvas.width, sheetCanvas.height);
        selState = Math.min(selState, Math.max(0, meta.states.length - 1));
        selDir = 0; selFrame = 0;
        zoom = meta.width <= 32 ? 10 : meta.width <= 64 ? 6 : 4;
        zoomRange.value = String(zoom);
        zoomLabel.textContent = zoom + "\xD7";
        undoStack.length = 0;
        redoStack.length = 0;
        saveStatus.textContent = fmt("loaded", { bytes: msg.sizeBytes || 0 });
        renderAll();
        break;
      }
      case "undo":
        performUndo();
        break;
      case "redo":
        performRedo();
        break;
      case "requestExport": {
        try {
          vscode.postMessage({
            type: "exportState",
            requestId: msg.requestId,
            payload: exportPayload()
          });
        } catch (err) {
          vscode.postMessage({
            type: "exportState",
            requestId: msg.requestId,
            error: String(err)
          });
        }
        break;
      }
      case "saved": {
        saveStatus.textContent = fmt("saved", { bytes: msg.bytesWritten, count: msg.stateCount });
        break;
      }
      case "importPngData": {
        const st = activeState();
        if (!st) break;
        const img = new Image();
        img.src = msg.dataUrl;
        await img.decode();
        const before = cloneSnapshot();
        const tmp = document.createElement("canvas");
        tmp.width = meta.width; tmp.height = meta.height;
        const tctx = tmp.getContext("2d");
        tctx.imageSmoothingEnabled = false;
        tctx.drawImage(img, 0, 0, meta.width, meta.height);
        const imported = tctx.getImageData(0, 0, meta.width, meta.height);
        writeCell(slotIndex(st, selDir, selFrame), imported);
        commitEdit("Import PNG", before);
        renderAll();
        break;
      }
    }
  });

  vscode.postMessage({ type: "ready" });
})();
</script>
</body>
</html>`}var vscode3=__toESM(require("vscode")),crypto2=__toESM(require("crypto")),http=__toESM(require("http")),https=__toESM(require("https")),path3=__toESM(require("path"));var openDmmPanels=new Map,DMI_BATCH_SIZE=12,GAGS_BATCH_SIZE=24;async function openDmmPreviewPanel(fileUriOrPath,host,options){let fileUri=typeof fileUriOrPath=="string"?vscode3.Uri.file(fileUriOrPath):fileUriOrPath,filePath=fileUri.fsPath,existing=openDmmPanels.get(filePath);if(existing){existing.updateOptions(options),existing.panel.reveal(vscode3.ViewColumn.Beside),options?.focusTarget&&await existing.focusOn(options.focusTarget);return}let panel=vscode3.window.createWebviewPanel("dmrun.dmmPreview",t("dmm.panelTitle",{name:path3.basename(filePath)}),vscode3.ViewColumn.Beside,{enableScripts:!0,retainContextWhenHidden:!0}),handle=attachDmmWebview(panel,fileUri,host,options,()=>{openDmmPanels.delete(filePath)});openDmmPanels.set(filePath,handle)}var DmmReadonlyEditorProvider=class{static viewType="dmrun.dmmViewer";host;constructor(host){this.host=host}async openCustomDocument(uri,_openContext,_token){return{uri,dispose(){}}}async resolveCustomEditor(document,webviewPanel,_token){webviewPanel.webview.options={enableScripts:!0},attachDmmWebview(webviewPanel,document.uri,this.host)}};async function callCustomRpc(client,method,params,timeoutMs=2e4){if(typeof client.customRequest=="function")return client.customRequest(method,params,void 0,timeoutMs);if(typeof client.sendCustomRequest=="function")return client.sendCustomRequest(method,params);throw new Error(`LSP client does not support custom request '${method}'`)}function toWorkspaceRelativePosix(filePath,assetRoot){let candidates=[];for(let folder of vscode3.workspace?.workspaceFolders??[])candidates.push(folder.uri.fsPath);assetRoot&&candidates.push(assetRoot);for(let root of candidates){let rel=path3.relative(root,filePath).split(path3.sep).join("/");if(rel&&!rel.startsWith("..")&&!path3.isAbsolute(rel))return rel}return path3.basename(filePath)}function postStudioAtelierJson(route,body){let cfg=vscode3.workspace?.getConfiguration?.("dmrun"),baseUrl=(cfg?.get("studioUrl","http://127.0.0.1:8400")||"http://127.0.0.1:8400").replace(/\/+$/,""),adminToken=(cfg?.get("adminToken","")||"").trim(),targetUrl=new URL(`${baseUrl}${route}`),payload=JSON.stringify(body),transport=targetUrl.protocol==="https:"?https:http,headers={"Content-Type":"application/json","Content-Length":Buffer.from(payload,"utf8").length};return adminToken&&(headers.Authorization=`Bearer ${adminToken}`),new Promise((resolve2,reject)=>{let req=transport.request({protocol:targetUrl.protocol,hostname:targetUrl.hostname,port:targetUrl.port||(targetUrl.protocol==="https:"?443:80),path:`${targetUrl.pathname}${targetUrl.search}`,method:"POST",headers,timeout:15e3},res=>{let chunks=[];res.on("data",c=>chunks.push(c)),res.on("end",()=>{let text=Buffer.concat(chunks).toString("utf8"),status=res.statusCode??0;if(status<200||status>=300){let errDetail=text.trim();try{let parsed=JSON.parse(text);errDetail=parsed.error||parsed.message||errDetail}catch{}reject(new Error(errDetail||`Atelier HTTP ${status}`));return}try{resolve2(JSON.parse(text))}catch(err){reject(new Error(`Invalid JSON from Atelier: ${String(err)}`))}})});req.on("timeout",()=>req.destroy(new Error(`Timed out contacting ${targetUrl.href}`))),req.on("error",err=>reject(err)),req.write(payload),req.end()})}function attachDmmWebview(panel,fileUri,host,initialOptions,onDisposeExtra){let filePath=fileUri.fsPath;panel.webview.html=buildDmmPreviewHtml(panel.webview,path3.basename(filePath));let activeOptions=initialOptions,currentZ=initialOptions?.focusTarget?.z??1,currentAssetRoot=path3.dirname(filePath),loadGeneration=0,webviewReady=!1,pendingFocus=initialOptions?.focusTarget??null,disposed=!1,resolveLspClient=()=>activeOptions?.lspClient?activeOptions.lspClient:host.getLspClient?host.getLspClient():null,readRegion=async(x,y,z,width=1,height=1)=>{if(activeOptions?.readRegion)return activeOptions.readRegion(filePath,x,y,z,width,height);if(host.readRegion)return host.readRegion(filePath,x,y,z,width,height);let bridgeEdit=host.bridge;if(typeof bridgeEdit.dmmRegion=="function")return bridgeEdit.dmmRegion(filePath,x,y,z,width,height);let rpcClient=resolveLspClient();if(rpcClient&&rpcClient.isRunning!==!1)try{return await callCustomRpc(rpcClient,"dmrun/dmm/region",{path:filePath,x,y,z,width,height})}catch{}let relPath=toWorkspaceRelativePosix(filePath,currentAssetRoot);return postStudioAtelierJson("/api/v1/atelier/dmm/region",{path:relPath,x,y,z,width,height})},saveTileEdits=async(sha256,edits,pruneUnusedKeys=!1)=>{if(activeOptions?.saveTileEdits)return activeOptions.saveTileEdits(filePath,sha256,edits,pruneUnusedKeys);if(host.saveTileEdits)return host.saveTileEdits(filePath,sha256,edits,pruneUnusedKeys);let bridgeEdit=host.bridge;if(typeof bridgeEdit.dmmSave=="function")return bridgeEdit.dmmSave(filePath,sha256,edits,pruneUnusedKeys);let rpcClient=resolveLspClient();if(rpcClient&&rpcClient.isRunning!==!1)try{return await callCustomRpc(rpcClient,"dmrun/dmm/save",{path:filePath,sha256,edits,prune_unused_keys:pruneUnusedKeys})}catch{}let relPath=toWorkspaceRelativePosix(filePath,currentAssetRoot);return postStudioAtelierJson("/api/v1/atelier/dmm/save",{path:relPath,sha256,edits,prune_unused_keys:pruneUnusedKeys})},triggerHotReload=async()=>{if(activeOptions?.onHotReload){await activeOptions.onHotReload();return}if(host.onHotReload){await host.onHotReload();return}await vscode3.commands.executeCommand("dmrun.hotReload")},streamDmiAndGags=async(scene,gen)=>{let assetRoot=scene.asset_root||path3.dirname(filePath),paths=scene.dmi_paths??[],loadedCount=0;for(let i=0;i<paths.length;i+=DMI_BATCH_SIZE){if(disposed||gen!==loadGeneration)return;let batch=paths.slice(i,i+DMI_BATCH_SIZE);try{let res=await host.bridge.loadDmiBundles(assetRoot,batch);if(disposed||gen!==loadGeneration)return;loadedCount+=batch.length,panel.webview.postMessage({type:"dmiBatch",gen,bundles:res.bundles,loaded:loadedCount,total:paths.length})}catch{loadedCount+=batch.length}}let gagsMap=new Map;for(let k of scene.keys??[])for(let p of k.prefabs??[])if(p.gags_config&&p.gags_colors){let gKey=`${p.gags_config}|${p.gags_colors}|${p.icon??""}|${p.icon_state??""}|${p.dir}`;gagsMap.has(gKey)||gagsMap.set(gKey,{icon:p.icon??void 0,state:p.icon_state??void 0,dir:p.dir||2,frame:0,gags_config:p.gags_config,gags_colors:p.gags_colors})}let gagsEntries=Array.from(gagsMap.entries());for(let i=0;i<gagsEntries.length;i+=GAGS_BATCH_SIZE){if(disposed||gen!==loadGeneration)return;let slice=gagsEntries.slice(i,i+GAGS_BATCH_SIZE);try{let res=await host.bridge.resolveSprites(assetRoot,slice.map(([,req])=>req));if(disposed||gen!==loadGeneration)return;let resolved=[];res.items.forEach((item,idx)=>{item.ok&&item.png_base64&&resolved.push({key:slice[idx][0],png_base64:item.png_base64,width:item.width??32,height:item.height??32})}),resolved.length>0&&panel.webview.postMessage({type:"gagsBatch",gen,items:resolved})}catch{}}},loadScene=async(z,opts)=>{let gen=++loadGeneration,focusNow=pendingFocus&&(pendingFocus.z??z)===z?pendingFocus:null;focusNow&&(pendingFocus=null);try{let scene=await host.bridge.dmmScene(filePath,z);if(disposed||gen!==loadGeneration)return;currentZ=scene.z_level,currentAssetRoot=scene.asset_root||path3.dirname(filePath),panel.webview.postMessage({type:"scene",gen,scene,preserveCamera:opts?.preserveCamera===!0,selectTile:opts?.selectTile??null,focusTarget:focusNow}),streamDmiAndGags(scene,gen)}catch(err){try{let summary=await host.bridge.dmmSummary(filePath,z);if(disposed||gen!==loadGeneration)return;currentZ=summary.z_level,panel.webview.postMessage({type:"scene",gen,preserveCamera:opts?.preserveCamera===!0,selectTile:opts?.selectTile??null,focusTarget:focusNow,scene:{...summary,tile_size:32,asset_root:path3.dirname(filePath),resolved_types:0,total_types:0,keys:[],grid:[],dmi_paths:[]}})}catch{panel.webview.postMessage({type:"error",message:err instanceof Error?err.message:String(err)})}}},focusOn=async target=>{let targetZ=target.z??currentZ??1;if(pendingFocus={...target,z:targetZ},!webviewReady){currentZ=targetZ;return}targetZ!==currentZ?await loadScene(targetZ):(pendingFocus=null,panel.webview.postMessage({type:"focusTile",target:{...target,z:targetZ}}))},sub=panel.webview.onDidReceiveMessage(async raw=>{if(!raw||typeof raw!="object")return;let msg=raw;switch(msg.type){case"ready":webviewReady=!0,await loadScene(pendingFocus?.z??currentZ);break;case"selectZ":await loadScene(Number(msg.z)||1);break;case"inspectTile":{let x=Number(msg.x)||1,y=Number(msg.y)||1,z=Number(msg.z)||currentZ;try{let tile=await host.bridge.dmmTile(filePath,x,y,z);panel.webview.postMessage({type:"tile",tile})}catch(err){panel.webview.postMessage({type:"error",message:err instanceof Error?err.message:String(err)})}break}case"saveTile":{let x=Math.round(Number(msg.x)||0),y=Math.round(Number(msg.y)||0),z=Math.round(Number(msg.z)||currentZ),rawStack=Array.isArray(msg.stack)?msg.stack:[];if(x<1||y<1||z<1||rawStack.length===0){panel.webview.postMessage({type:"tileSaved",ok:!1,error:"Invalid tile coordinates or empty prefab stack."});return}let stack=[];for(let item of rawStack){if(!item||typeof item!="object")continue;let rec=item,p=String(rec.path??"").trim();if(!p.startsWith("/")){panel.webview.postMessage({type:"tileSaved",ok:!1,error:`Invalid DM prefab path '${p}' (must start with '/').`});return}let rawVars=Array.isArray(rec.vars)?rec.vars:[],vars=[];for(let v of rawVars){if(!v||typeof v!="object")continue;let vr=v,k=String(vr.key??"").trim(),val=String(vr.value??"").trim();k&&val&&vars.push({key:k,value:val})}let entry={path:p,vars};typeof rec.kind=="string"&&rec.kind.trim()&&(entry.kind=rec.kind.trim()),stack.push(entry)}try{let region=await readRegion(x,y,z,1,1),result=await saveTileEdits(region.sha256,[{x,y,z,stack}],!1);await loadScene(z,{preserveCamera:!0,selectTile:{x,y,z}}),panel.webview.postMessage({type:"tileSaved",ok:!0,x,y,z,result})}catch(err){panel.webview.postMessage({type:"tileSaved",ok:!1,error:err instanceof Error?err.message:String(err)})}break}case"hotReload":{try{await triggerHotReload(),panel.webview.postMessage({type:"toast",level:"ok",text:"Triggered DMRun Hot Reload."})}catch(err){panel.webview.postMessage({type:"toast",level:"error",text:`Hot Reload failed: ${err instanceof Error?err.message:String(err)}`})}break}case"search":{let query=String(msg.query??"").trim();if(!query){panel.webview.postMessage({type:"searchResult",result:null});return}try{let result=await host.bridge.dmmSearch(filePath,query);panel.webview.postMessage({type:"searchResult",result})}catch(err){panel.webview.postMessage({type:"error",message:err instanceof Error?err.message:String(err)})}break}case"gotoType":{let tp=String(msg.path??"");tp&&await host.onGotoTypePath(tp);break}case"openDmi":{let rel=String(msg.icon??"");rel&&host.onOpenDmiFile&&await host.onOpenDmiFile(currentAssetRoot,rel);break}case"openText":{await vscode3.window.showTextDocument(fileUri,{preview:!1});break}}});return panel.onDidDispose(()=>{disposed=!0,loadGeneration+=1,sub.dispose(),onDisposeExtra?.()}),{panel,focusOn,updateOptions(nextOpts){nextOpts&&(activeOptions={...activeOptions,...nextOpts})}}}function buildDmmPreviewHtml(webview,title){let nonce=crypto2.randomBytes(16).toString("hex"),i18n=getWebviewMessages("web.dmm."),i18nJson=JSON.stringify(i18n).replace(/</g,"\\u003c");return`<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta http-equiv="Content-Security-Policy" content="${["default-src 'none'",`img-src ${webview.cspSource} data: blob:`,"style-src 'unsafe-inline'",`script-src 'nonce-${nonce}'`].join("; ")}" />
<title>DMRun World Map \u2014 ${escapeHtml(title)}</title>
<style>
  :root {
    --bg: var(--vscode-editor-background, #181a1f);
    --panel: var(--vscode-sideBar-background, #22252b);
    --border: var(--vscode-panel-border, #383c44);
    --fg: var(--vscode-editor-foreground, #dcdfe4);
    --muted: var(--vscode-descriptionForeground, #9aa0a6);
    --accent: var(--vscode-button-background, #2b67d5);
    --accent-fg: var(--vscode-button-foreground, #ffffff);
    --input-bg: var(--vscode-input-background, #2c313a);
    --input-fg: var(--vscode-input-foreground, #dcdfe4);
    --danger: #e06c75;
    --ok: #92c34a;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, sans-serif); font-size: 12px;
  }
  .layout {
    display: grid; grid-template-columns: 1fr 348px; grid-template-rows: auto auto 1fr;
    width: 100%; height: 100%;
  }
  .topbar {
    grid-column: 1 / 3; display: flex; flex-wrap: wrap; align-items: center; gap: 6px;
    padding: 6px 10px; background: var(--panel); border-bottom: 1px solid var(--border);
  }
  .layerbar {
    grid-column: 1 / 3; display: flex; flex-wrap: wrap; align-items: center; gap: 6px;
    padding: 4px 10px; background: var(--bg); border-bottom: 1px solid var(--border);
  }
  .badge {
    font-size: 11px; color: var(--muted); border: 1px solid var(--border);
    padding: 2px 6px; border-radius: 3px; white-space: nowrap;
  }
  .badge.ok { color: var(--ok); border-color: rgba(146,195,74,.45); }
  .badge.warn { color: #f0b24a; border-color: rgba(240,178,74,.45); }
  .spacer { flex: 1; }
  button, input, select {
    background: var(--input-bg); color: var(--input-fg); border: 1px solid var(--border);
    border-radius: 3px; padding: 3px 7px; font-size: 12px;
  }
  button { cursor: pointer; }
  button:hover { border-color: var(--accent); }
  button:disabled { opacity: 0.55; cursor: not-allowed; }
  button.primary { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  button.danger { color: var(--danger); border-color: rgba(224,108,117,.45); }
  button.danger:hover { border-color: var(--danger); }
  button.toggle.active { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  .layer-chip {
    display: inline-flex; align-items: center; gap: 4px; cursor: pointer; user-select: none;
    padding: 2px 7px; border-radius: 3px; border: 1px solid var(--border);
    background: var(--panel); font-size: 11px;
  }
  .layer-chip input { margin: 0; padding: 0; border: 0; }
  .map-stage {
    position: relative; overflow: hidden; background: #090d14;
    user-select: none; -webkit-user-select: none;
  }
  #mapCanvas {
    display: block; width: 100%; height: 100%; cursor: crosshair;
  }
  #mapCanvas.panning { cursor: grab; }
  #mapCanvas.dragging { cursor: grabbing; }
  .hud-bottom {
    position: absolute; right: 10px; bottom: 10px; pointer-events: none;
    display: flex; align-items: center; gap: 6px;
    background: rgba(16, 20, 28, 0.86); color: #e6edf3;
    border: 1px solid rgba(255,255,255,0.14); border-radius: 4px;
    padding: 4px 8px; font-size: 11px; font-family: var(--vscode-editor-font-family, monospace);
  }
  .hud-hint {
    position: absolute; left: 10px; top: 8px; pointer-events: none;
    background: rgba(16, 20, 28, 0.72); color: #b8c2d0;
    border: 1px solid rgba(255,255,255,0.10); border-radius: 4px;
    padding: 3px 7px; font-size: 11px;
  }
  .toast {
    position: absolute; right: 10px; top: 8px; z-index: 25;
    display: none; max-width: 340px;
    background: var(--panel); color: var(--fg);
    border: 1px solid var(--border); border-left: 3px solid var(--accent);
    border-radius: 3px; padding: 6px 10px; font-size: 11.5px; line-height: 1.35;
  }
  .toast.show { display: block; }
  .toast.ok { border-left-color: var(--ok); }
  .toast.error { border-left-color: var(--danger); color: var(--danger); }
  .minimap-dock {
    position: absolute; left: 10px; bottom: 10px;
    background: rgba(16, 20, 28, 0.90); border: 1px solid rgba(255,255,255,0.22);
    border-radius: 4px; padding: 4px; box-shadow: 0 4px 16px rgba(0,0,0,0.45);
  }
  .minimap-dock.hidden { display: none; }
  #minimapCanvas {
    display: block; image-rendering: pixelated; cursor: pointer;
    max-width: 196px; max-height: 196px;
  }
  .sidebar {
    background: var(--panel); border-left: 1px solid var(--border);
    display: flex; flex-direction: column; overflow: hidden;
  }
  .section { padding: 8px; border-bottom: 1px solid var(--border); }
  .section-title { font-weight: 600; font-size: 11px; text-transform: uppercase; color: var(--muted); margin-bottom: 6px; }
  .scroll { flex: 1; overflow-y: auto; padding: 8px; display: flex; flex-direction: column; gap: 6px; }
  .prefab {
    border: 1px solid var(--border); border-radius: 4px; padding: 6px; background: var(--bg);
    display: grid; grid-template-columns: 36px 1fr; gap: 8px; align-items: start;
  }
  .prefab-thumb {
    width: 36px; height: 36px; border: 1px solid var(--border); border-radius: 3px;
    background: repeating-conic-gradient(#262a33 0% 25%, #1d2028 0% 50%) 50% / 8px 8px;
    image-rendering: pixelated; display: block;
  }
  .prefab-body { min-width: 0; }
  .prefab-head { display: flex; align-items: center; justify-content: space-between; gap: 4px; }
  .prefab-path {
    font-family: var(--vscode-editor-font-family, monospace); font-weight: 600; font-size: 11.5px;
    color: var(--vscode-textLink-foreground, #8fb4ff); cursor: pointer; word-break: break-all;
  }
  .prefab-path:hover { text-decoration: underline; }
  .prefab-meta {
    display: flex; flex-wrap: wrap; align-items: center; gap: 4px; margin-top: 3px;
    font-size: 10.5px; color: var(--muted);
  }
  .kind-pill { font-size: 10px; padding: 1px 5px; border-radius: 3px; border: 1px solid var(--border); color: var(--muted); flex: none; }
  .mini-btn { font-size: 10px; padding: 1px 5px; border-radius: 3px; }
  .mini-btn.active { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  .vars {
    margin-top: 4px; font-family: var(--vscode-editor-font-family, monospace); font-size: 10.5px;
    color: var(--muted); word-break: break-word; line-height: 1.4;
  }
  .legend { display: flex; flex-wrap: wrap; gap: 5px; }
  .legend-item { display: inline-flex; align-items: center; gap: 4px; font-size: 10.5px; color: var(--muted); }
  .swatch { width: 9px; height: 9px; border-radius: 2px; display: inline-block; }
  .match-row {
    padding: 4px 6px; border: 1px solid var(--border); border-radius: 3px; cursor: pointer;
    font-family: var(--vscode-editor-font-family, monospace); font-size: 11px;
  }
  .match-row:hover { border-color: var(--accent); background: rgba(143,180,255,0.08); }

  /* Collapsible Lossless Tile Editor */
  .edit-drawer {
    border: 1px solid var(--border); border-radius: 4px; background: var(--bg);
    padding: 0; overflow: hidden;
  }
  .edit-drawer > summary {
    list-style: none; cursor: pointer; user-select: none;
    display: flex; align-items: center; justify-content: space-between; gap: 6px;
    padding: 6px 8px; font-size: 11px; font-weight: 600;
    background: var(--panel); color: var(--fg);
  }
  .edit-drawer > summary::-webkit-details-marker { display: none; }
  .edit-drawer > summary::before {
    content: "\u25B8"; display: inline-block; margin-right: 4px; color: var(--muted);
  }
  .edit-drawer[open] > summary::before { content: "\u25BE"; }
  .edit-drawer[open] > summary { border-bottom: 1px solid var(--border); }
  .edit-body {
    padding: 7px 8px; display: flex; flex-direction: column; gap: 6px;
  }
  .edit-row {
    display: flex; align-items: center; gap: 4px;
  }
  .edit-row input {
    flex: 1; min-width: 0; font-size: 11px; padding: 3px 6px;
    font-family: var(--vscode-editor-font-family, monospace);
  }
  .edit-actions {
    display: flex; flex-wrap: wrap; align-items: center; gap: 5px;
    padding-top: 2px;
  }
  .dirty-pill {
    font-size: 10px; padding: 1px 5px; border-radius: 3px;
    color: #f0b24a; border: 1px solid rgba(240,178,74,.5);
    background: rgba(240,178,74,.08);
  }
  .prefab-edit-bar {
    margin-top: 5px; padding-top: 5px; border-top: 1px dashed var(--border);
    display: flex; flex-direction: column; gap: 4px;
  }
  .dir-strip {
    display: flex; flex-wrap: wrap; align-items: center; gap: 3px;
  }
  .var-edit-row {
    display: flex; align-items: center; gap: 3px;
    font-family: var(--vscode-editor-font-family, monospace); font-size: 10.5px;
  }
  .var-key-tag {
    color: var(--muted); max-width: 92px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .var-edit-row input {
    flex: 1; min-width: 0; font-size: 10.5px; padding: 1px 5px;
    font-family: var(--vscode-editor-font-family, monospace);
  }
  .var-add-row {
    display: flex; align-items: center; gap: 3px; margin-top: 2px;
  }
  .var-add-row input {
    font-size: 10.5px; padding: 2px 5px; min-width: 0;
    font-family: var(--vscode-editor-font-family, monospace);
  }
</style>
</head>
<body>
<div class="layout">
  <div class="topbar">
    <strong id="mapTitle">${escapeHtml(title)}</strong>
    <span class="badge" id="dimInfo">${escapeHtml(i18n.loading)}</span>
    <span class="badge" id="countInfo">\u2014</span>
    <span class="badge" id="spriteInfo">\u2014</span>
    <label>Z: <select id="zSelect"></select></label>
    <button id="btnZoomOut" title="-">\u2212</button>
    <span class="badge" id="zoomLabel">100%</span>
    <button id="btnZoomIn" title="+">+</button>
    <button id="btnReset1x">${escapeHtml(i18n.reset1x)}</button>
    <button id="btnFit">${escapeHtml(i18n.fit)}</button>
    <button id="btnPan" class="toggle">${escapeHtml(i18n.panMode)}</button>
    <button id="btnMinimap" class="toggle active">${escapeHtml(i18n.minimap)}</button>
    <span class="spacer"></span>
    <button id="btnTopHotReload" title="Trigger DMRun Hot Reload">Hot Reload</button>
    <button id="btnOpenText">${escapeHtml(i18n.openRaw)}</button>
  </div>

  <div class="layerbar">
    <label class="layer-chip"><input type="checkbox" id="chkArea" />${escapeHtml(i18n.layerArea)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkTurf" checked />${escapeHtml(i18n.layerTurf)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkObj" checked />${escapeHtml(i18n.layerObj)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkMob" checked />${escapeHtml(i18n.layerMob)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkHelper" />${escapeHtml(i18n.layerHelper)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkGrid" />${escapeHtml(i18n.layerGrid)}</label>
  </div>

  <div class="map-stage" id="mapStage">
    <canvas id="mapCanvas"></canvas>
    <div class="hud-hint">${escapeHtml(i18n.panHint)}</div>
    <div class="toast" id="statusToast"></div>
    <div class="minimap-dock" id="minimapDock">
      <canvas id="minimapCanvas"></canvas>
    </div>
    <div class="hud-bottom" id="coordHud">(\u2014, \u2014, 1)</div>
  </div>

  <div class="sidebar">
    <div class="section">
      <div class="section-title">${escapeHtml(i18n.searchTitle)}</div>
      <div style="display:flex;gap:4px">
        <input type="text" id="searchInput" placeholder="/obj/machinery/door..." style="flex:1;min-width:0" />
        <button id="btnSearch" class="primary">${escapeHtml(i18n.searchBtn)}</button>
        <button id="btnClearSearch" style="display:none">${escapeHtml(i18n.clearSearch)}</button>
      </div>
    </div>
    <div class="section">
      <div class="section-title">${escapeHtml(i18n.legend)}</div>
      <div class="legend" id="legendBox"></div>
    </div>
    <div class="scroll" id="inspectorBody">
      <div style="color:var(--muted)">${escapeHtml(i18n.clickHint)}</div>
    </div>
  </div>
</div>

<script nonce="${nonce}">
(function () {
  const I18N = ${i18nJson};
  function fmt(key, vars) {
    let s = I18N[key] || key;
    if (vars) {
      for (const [k, v] of Object.entries(vars)) s = s.replaceAll("{" + k + "}", String(v));
    }
    return s;
  }

  const vscode = acquireVsCodeApi();
  const stage = document.getElementById("mapStage");
  const canvas = document.getElementById("mapCanvas");
  const ctx = canvas.getContext("2d");
  const miniCanvas = document.getElementById("minimapCanvas");
  const miniCtx = miniCanvas.getContext("2d");
  const miniDock = document.getElementById("minimapDock");
  const coordHud = document.getElementById("coordHud");
  const dimInfo = document.getElementById("dimInfo");
  const countInfo = document.getElementById("countInfo");
  const spriteInfo = document.getElementById("spriteInfo");
  const zoomLabel = document.getElementById("zoomLabel");
  const zSelect = document.getElementById("zSelect");
  const legendBox = document.getElementById("legendBox");
  const inspectorBody = document.getElementById("inspectorBody");
  const searchInput = document.getElementById("searchInput");
  const btnClearSearch = document.getElementById("btnClearSearch");
  const statusToast = document.getElementById("statusToast");

  const chkArea = document.getElementById("chkArea");
  const chkTurf = document.getElementById("chkTurf");
  const chkObj = document.getElementById("chkObj");
  const chkMob = document.getElementById("chkMob");
  const chkHelper = document.getElementById("chkHelper");
  const chkGrid = document.getElementById("chkGrid");
  const btnPan = document.getElementById("btnPan");
  const btnMinimap = document.getElementById("btnMinimap");

  // BYOND dir order inside a DMI state (4-dir: S,N,E,W; 8-dir: S,N,E,W,SE,SW,NE,NW)
  const BYOND_DIRS_4 = [2, 1, 4, 8];
  const BYOND_DIRS_8 = [2, 1, 4, 8, 6, 10, 5, 9];
  const QUICK_DIRS = [
    { dir: 1, label: "N (1)" },
    { dir: 2, label: "S (2)" },
    { dir: 4, label: "E (4)" },
    { dir: 8, label: "W (8)" }
  ];
  const NAMED_COLORS = {
    black: [0,0,0], white: [255,255,255], red: [255,0,0], green: [0,128,0],
    blue: [0,0,255], cyan: [0,255,255], aqua: [0,255,255], yellow: [255,255,0],
    orange: [255,165,0], purple: [128,0,128], pink: [255,192,203],
    gray: [128,128,128], grey: [128,128,128], silver: [192,192,192],
    gold: [255,215,0], teal: [0,128,128], lime: [0,255,0], maroon: [128,0,0],
    navy: [0,0,128], olive: [128,128,0], magenta: [255,0,255], brown: [165,42,42]
  };

  let scene = null;
  let activeGen = 0;
  let minimapImg = null;
  const dmiSheets = new Map();       // relPath -> { img, meta, stateMap: Map<string, stateDto> }
  const gagsSprites = new Map();     // gagsKey -> ImageBitmap | HTMLImageElement
  const tintedCache = new Map();     // cacheKey -> HTMLCanvasElement
  const MAX_TINTED_CACHE = 4096;

  // Camera state: center tile (cx, cy) in 1-based BYOND coordinates, tilePx = pixels per tile
  let cam = { cx: 1, cy: 1, tilePx: 32 };
  let selectedTile = null;           // { x, y, z }
  let focusRing = null;              // { x, y, z, label?, startedAt }
  let pendingFocus = null;           // { x, y, z, label? } when waiting for Z-level load
  let hoveredTile = null;            // { x, y }
  let searchHits = [];               // [{ x, y, z, path }]
  let panTool = false;
  let spaceDown = false;
  let dragging = null;               // { startX, startY, origCx, origCy, moved }
  let miniDragging = false;
  let renderPending = false;
  let toastTimer = null;

  // Inline lossless tile editing state for selectedTile
  let editDrawerOpen = false;
  let draftTileKey = null;           // "x,y,z"
  let draftStack = null;             // Array<{ path, kind, vars: [{key, value}], _preview }>
  let draftDirty = false;
  let draftSaving = false;
  let lastTileDto = null;

  const layers = {
    area: false,
    turf: true,
    obj: true,
    mob: true,
    helper: false,
    grid: false
  };

  function showToast(text, level) {
    statusToast.textContent = text;
    statusToast.className = "toast show " + (level || "ok");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      statusToast.classList.remove("show");
    }, level === "error" ? 6500 : 3800);
  }

  function inferKindFromPath(p) {
    const s = String(p || "").trim();
    if (s === "/turf" || s.startsWith("/turf/")) return "turf";
    if (s === "/area" || s.startsWith("/area/")) return "area";
    if (s === "/obj" || s.startsWith("/obj/")) return "obj";
    if (s === "/mob" || s.startsWith("/mob/")) return "mob";
    return "other";
  }

  function isValidDmIdent(k) {
    return /^[A-Za-z_][A-Za-z0-9_]*$/.test(k);
  }

  function requestRender() {
    if (!renderPending) {
      renderPending = true;
      requestAnimationFrame(() => {
        renderPending = false;
        renderMain();
        renderMinimap();
        if (focusRing && performance.now() - focusRing.startedAt < 2600) {
          requestRender();
        }
      });
    }
  }

  function resizeCanvas() {
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const w = Math.max(1, stage.clientWidth);
    const h = Math.max(1, stage.clientHeight);
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    requestRender();
  }
  new ResizeObserver(resizeCanvas).observe(stage);

  function parseColorRgba(raw) {
    if (!raw) return null;
    const s = String(raw).trim().replace(/^["']|["']$/g, "").toLowerCase();
    if (!s || s === "null" || s === "none" || s === "#ffffff" || s === "#fff" || s === "white") {
      return null;
    }
    if (s.startsWith("#")) {
      const hex = s.slice(1);
      if (hex.length === 3 && /^[0-9a-f]{3}$/.test(hex)) {
        return [parseInt(hex[0],16)*17, parseInt(hex[1],16)*17, parseInt(hex[2],16)*17, 1];
      }
      if (hex.length === 6 && /^[0-9a-f]{6}$/.test(hex)) {
        return [parseInt(hex.slice(0,2),16), parseInt(hex.slice(2,4),16), parseInt(hex.slice(4,6),16), 1];
      }
      if (hex.length === 8 && /^[0-9a-f]{8}$/.test(hex)) {
        return [
          parseInt(hex.slice(0,2),16), parseInt(hex.slice(2,4),16),
          parseInt(hex.slice(4,6),16), parseInt(hex.slice(6,8),16) / 255
        ];
      }
    }
    if (NAMED_COLORS[s]) {
      const c = NAMED_COLORS[s];
      return [c[0], c[1], c[2], 1];
    }
    const m = /^rgba?\\(\\s*(\\d+)\\s*,\\s*(\\d+)\\s*,\\s*(\\d+)(?:\\s*,\\s*([\\d.]+))?\\s*\\)$/.exec(s);
    if (m) {
      const a = m[4] !== undefined ? (Number(m[4]) > 1 ? Number(m[4]) / 255 : Number(m[4])) : 1;
      return [Number(m[1]), Number(m[2]), Number(m[3]), Math.max(0, Math.min(1, a))];
    }
    return null;
  }

  function hashColor(str) {
    let h = 2166136261;
    for (let i = 0; i < str.length; i++) {
      h ^= str.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    const hue = Math.abs(h) % 360;
    return "hsla(" + hue + ", 55%, 52%, 0.24)";
  }

  function dirOffset(dirs, dir) {
    if (dirs <= 1) return 0;
    if (dirs === 4) {
      const idx = BYOND_DIRS_4.indexOf(dir);
      if (idx >= 0) return idx;
      if (dir === 5 || dir === 9) return 1;
      if (dir === 6 || dir === 10) return 0;
      return 0;
    }
    if (dirs === 8) {
      const idx = BYOND_DIRS_8.indexOf(dir);
      return idx >= 0 ? idx : 0;
    }
    return 0;
  }

  function resolveSpriteDraw(prefab) {
    if (prefab.gags_config && prefab.gags_colors) {
      const gKey = prefab.gags_config + "|" + prefab.gags_colors + "|" + (prefab.icon || "") + "|" + (prefab.icon_state || "") + "|" + (prefab.dir || 2);
      const gImg = gagsSprites.get(gKey);
      if (gImg) {
        return { img: gImg, sx: 0, sy: 0, sw: gImg.width, sh: gImg.height, tint: null };
      }
    }
    if (!prefab.icon) return null;
    const sheet = dmiSheets.get(prefab.icon);
    if (!sheet || !sheet.img) return null;

    const meta = sheet.meta;
    const stName = prefab.icon_state != null ? prefab.icon_state : "";
    let state = sheet.stateMap.get(stName);
    if (!state && prefab.base_icon_state) {
      state = sheet.stateMap.get(prefab.base_icon_state);
    }
    if (!state && stName !== "") {
      state = sheet.stateMap.get("");
    }
    if (!state && meta.states && meta.states.length > 0) {
      state = meta.states[0];
    }
    if (!state) {
      return { img: sheet.img, sx: 0, sy: 0, sw: sheet.img.width, sh: sheet.img.height, tint: parseColorRgba(prefab.color) };
    }
    const slot = state.first_slot + dirOffset(state.dirs || 1, prefab.dir || 2);
    const cols = Math.max(1, meta.cols || 1);
    const sw = Math.max(1, meta.width || 32);
    const sh = Math.max(1, meta.height || 32);
    const sx = (slot % cols) * sw;
    const sy = Math.floor(slot / cols) * sh;
    return {
      img: sheet.img,
      sx, sy, sw, sh,
      tint: parseColorRgba(prefab.color),
      cacheKey: prefab.icon + "|" + slot + "|" + (prefab.color || "")
    };
  }

  function getTintedCanvas(draw) {
    if (!draw.tint) return null;
    const key = draw.cacheKey;
    const existing = tintedCache.get(key);
    if (existing) return existing;
    const c = document.createElement("canvas");
    c.width = draw.sw;
    c.height = draw.sh;
    const tctx = c.getContext("2d");
    tctx.imageSmoothingEnabled = false;
    tctx.drawImage(draw.img, draw.sx, draw.sy, draw.sw, draw.sh, 0, 0, draw.sw, draw.sh);
    const imgData = tctx.getImageData(0, 0, draw.sw, draw.sh);
    const d = imgData.data;
    const [tr, tg, tb, ta] = draw.tint;
    for (let i = 0; i < d.length; i += 4) {
      if (d[i + 3] === 0) continue;
      d[i] = (d[i] * tr) >> 8;
      d[i + 1] = (d[i + 1] * tg) >> 8;
      d[i + 2] = (d[i + 2] * tb) >> 8;
      if (ta < 1) d[i + 3] = Math.round(d[i + 3] * ta);
    }
    tctx.putImageData(imgData, 0, 0);
    if (tintedCache.size >= MAX_TINTED_CACHE) {
      tintedCache.clear();
    }
    tintedCache.set(key, c);
    return c;
  }

  function isHelperPrefab(p) {
    if ((p.invisibility || 0) >= 60) return true;
    const lp = (p.path || "").toLowerCase();
    return lp.includes("/effect/mapping_helpers") || lp.includes("/effect/spawner") ||
      lp.includes("/effect/abstract") || lp.includes("/effect/landmark");
  }

  function prefabVisible(p) {
    if (p.kind === "area") return layers.area;
    if (p.kind === "turf") return layers.turf;
    if (p.kind === "mob") return layers.mob;
    if (isHelperPrefab(p)) return layers.helper;
    return layers.obj;
  }

  function sortKeyPrefabs(prefabs) {
    return prefabs
      .map((p, idx) => ({ p, idx }))
      .sort((a, b) => {
        const pa = a.p.plane || 0, pb = b.p.plane || 0;
        if (pa !== pb) return pa - pb;
        const la = a.p.layer ?? 2, lb = b.p.layer ?? 2;
        if (la !== lb) return la - lb;
        return a.idx - b.idx;
      })
      .map((x) => x.p);
  }

  function fallbackColorForPrefab(p) {
    const lp = (p.path || "").toLowerCase();
    if (p.kind === "turf") {
      if (lp.includes("space") || lp.includes("openspace")) return "#0b111c";
      if (lp.includes("wall")) return "#5a667a";
      if (lp.includes("window") || lp.includes("grille")) return "#4fa3c7";
      if (lp.includes("water") || lp.includes("lava")) return "#2563eb";
      return "#333b48";
    }
    if (p.kind === "mob") return "#ef4444";
    if (lp.includes("door") || lp.includes("airlock")) return "#eab308";
    if (lp.includes("machinery") || lp.includes("computer")) return "#38bdf8";
    return "#94a3b8";
  }

  function tileToScreen(x, y) {
    const w = stage.clientWidth;
    const h = stage.clientHeight;
    const sx = w / 2 + (x - cam.cx - 0.5) * cam.tilePx;
    const sy = h / 2 + (cam.cy - y - 0.5) * cam.tilePx;
    return [sx, sy];
  }

  function screenToTile(clientX, clientY) {
    if (!scene) return null;
    const rect = canvas.getBoundingClientRect();
    const px = clientX - rect.left;
    const py = clientY - rect.top;
    const tx = Math.floor((px - rect.width / 2) / cam.tilePx + cam.cx + 0.5);
    const ty = Math.floor(cam.cy + 0.5 - (py - rect.height / 2) / cam.tilePx);
    if (tx < 1 || tx > scene.width || ty < 1 || ty > scene.height) return null;
    return { x: tx, y: ty };
  }

  function updateZoomLabel() {
    const base = scene?.tile_size || 32;
    zoomLabel.textContent = Math.round((cam.tilePx / base) * 100) + "%";
  }

  function fitMapToView() {
    if (!scene) return;
    const w = Math.max(64, stage.clientWidth - 28);
    const h = Math.max(64, stage.clientHeight - 28);
    const fitPx = Math.min(w / scene.width, h / scene.height);
    cam.tilePx = Math.max(3, Math.min(96, fitPx));
    cam.cx = (scene.width + 1) / 2;
    cam.cy = (scene.height + 1) / 2;
    updateZoomLabel();
    requestRender();
  }

  function centerAt1x() {
    if (!scene) return;
    const base = scene.tile_size || 32;
    cam.tilePx = base;
    if (scene.suggested_center && scene.suggested_center.length === 2) {
      cam.cx = scene.suggested_center[0];
      cam.cy = scene.suggested_center[1];
    } else {
      cam.cx = (scene.width + 1) / 2;
      cam.cy = (scene.height + 1) / 2;
    }
    updateZoomLabel();
    requestRender();
  }

  function applyFocusTarget(target) {
    if (!target || !scene) return;
    const tz = target.z || scene.z_level;
    if (tz !== scene.z_level) {
      pendingFocus = { x: target.x, y: target.y, z: tz, label: target.label };
      vscode.postMessage({ type: "selectZ", z: tz });
      return;
    }
    const tx = Math.max(1, Math.min(scene.width, Math.round(target.x)));
    const ty = Math.max(1, Math.min(scene.height, Math.round(target.y)));
    cam.cx = tx;
    cam.cy = ty;
    if (cam.tilePx < 32) {
      cam.tilePx = Math.max(36, scene.tile_size || 32);
      updateZoomLabel();
    }
    selectedTile = { x: tx, y: ty, z: scene.z_level };
    focusRing = { x: tx, y: ty, z: scene.z_level, label: target.label || "", startedAt: performance.now() };
    coordHud.textContent = "(" + tx + ", " + ty + ", " + scene.z_level + ")";
    resetDraftState();
    requestRender();
    if (scene.grid && scene.grid.length > 0) {
      showTileInspector(tx, ty, scene.z_level);
    } else {
      vscode.postMessage({ type: "inspectTile", x: tx, y: ty, z: scene.z_level });
    }
  }

  function renderMain() {
    const w = stage.clientWidth;
    const h = stage.clientHeight;
    ctx.clearRect(0, 0, w, h);
    ctx.fillStyle = "#090d14";
    ctx.fillRect(0, 0, w, h);
    if (!scene) return;

    ctx.imageSmoothingEnabled = false;
    const tilePx = cam.tilePx;
    const baseTile = scene.tile_size || 32;
    const pxScale = tilePx / baseTile;

    // Fallback: if scene has no grid (summary-only fallback), draw minimap image cleanly.
    if (!scene.grid || scene.grid.length === 0) {
      if (minimapImg) {
        const [x0, y0] = tileToScreen(1, scene.height);
        ctx.drawImage(minimapImg, Math.round(x0), Math.round(y0), Math.round(scene.width * tilePx), Math.round(scene.height * tilePx));
      }
      drawOverlays(tilePx);
      return;
    }

    // Compute visible tile bounds with padding for large sprites / pixel offsets.
    const halfCols = w / (2 * tilePx) + 2;
    const halfRows = h / (2 * tilePx) + 2;
    const minX = Math.max(1, Math.floor(cam.cx - halfCols));
    const maxX = Math.min(scene.width, Math.ceil(cam.cx + halfCols));
    const minY = Math.max(1, Math.floor(cam.cy - halfRows));
    const maxY = Math.min(scene.height, Math.ceil(cam.cy + halfRows));

    // When zoomed very far out (< 6px/tile), draw minimap backdrop first for crisp overview.
    if (tilePx < 6 && minimapImg) {
      const [bx, by] = tileToScreen(1, scene.height);
      ctx.drawImage(minimapImg, Math.round(bx), Math.round(by), Math.round(scene.width * tilePx), Math.round(scene.height * tilePx));
    }

    // Draw visible tiles top-to-bottom (north -> south) so taller sprites overlap naturally.
    const sortedKeys = scene._sortedKeys;
    const grid = scene.grid;
    const mapW = scene.width;

    if (tilePx >= 4) {
      for (let y = maxY; y >= minY; y--) {
        const rowOff = (y - 1) * mapW;
        const sy = Math.round(h / 2 + (cam.cy - y - 0.5) * tilePx);
        const nextSy = Math.round(h / 2 + (cam.cy - (y - 1) - 0.5) * tilePx);
        const cellH = Math.max(1, nextSy - sy);

        for (let x = minX; x <= maxX; x++) {
          const kidx = grid[rowOff + (x - 1)];
          if (kidx < 0) continue;
          const prefabs = sortedKeys[kidx];
          if (!prefabs || prefabs.length === 0) continue;

          const sx = Math.round(w / 2 + (x - cam.cx - 0.5) * tilePx);
          const nextSx = Math.round(w / 2 + (x + 1 - cam.cx - 0.5) * tilePx);
          const cellW = Math.max(1, nextSx - sx);

          let areaPrefab = null;
          for (let i = 0; i < prefabs.length; i++) {
            const p = prefabs[i];
            if (p.kind === "area") {
              areaPrefab = p;
              continue;
            }
            if (!prefabVisible(p)) continue;

            const draw = resolveSpriteDraw(p);
            const alpha = (p.alpha ?? 255) / 255;
            if (alpha <= 0) continue;

            if (draw) {
              const prevAlpha = ctx.globalAlpha;
              if (alpha < 1) ctx.globalAlpha = prevAlpha * alpha;
              const offX = ((p.pixel_x || 0) + (p.pixel_w || 0)) * pxScale;
              const offY = -((p.pixel_y || 0) + (p.pixel_z || 0)) * pxScale;
              const dw = draw.sw * pxScale;
              const dh = draw.sh * pxScale;
              // BYOND anchors sprites at the bottom-left of the tile!
              const dx = Math.round(sx + offX);
              const dy = Math.round(sy + cellH - dh + offY);
              const tinted = draw.tint ? getTintedCanvas(draw) : null;
              if (tinted) {
                ctx.drawImage(tinted, 0, 0, draw.sw, draw.sh, dx, dy, Math.max(1, Math.round(dw)), Math.max(1, Math.round(dh)));
              } else {
                ctx.drawImage(draw.img, draw.sx, draw.sy, draw.sw, draw.sh, dx, dy, Math.max(1, Math.round(dw)), Math.max(1, Math.round(dh)));
              }
              if (alpha < 1) ctx.globalAlpha = prevAlpha;
            } else if (p.kind === "turf" || tilePx >= 10) {
              // Graceful fallback tile/dot if icon not loaded or missing
              ctx.fillStyle = fallbackColorForPrefab(p);
              if (p.kind === "turf") {
                ctx.fillRect(sx, sy, cellW, cellH);
              } else {
                const pad = Math.max(1, Math.floor(cellW * 0.2));
                ctx.fillRect(sx + pad, sy + pad, Math.max(2, cellW - pad * 2), Math.max(2, cellH - pad * 2));
              }
            }
          }

          // Optional Area tint overlay
          if (layers.area && areaPrefab && areaPrefab.path !== "/area/space") {
            ctx.fillStyle = hashColor(areaPrefab.path);
            ctx.fillRect(sx, sy, cellW, cellH);
          }
        }
      }
    }

    // Tile grid overlay
    if (layers.grid && tilePx >= 10) {
      ctx.strokeStyle = "rgba(180, 215, 255, 0.16)";
      ctx.lineWidth = 1;
      ctx.beginPath();
      for (let x = minX; x <= maxX + 1; x++) {
        const lx = Math.round(w / 2 + (x - cam.cx - 0.5) * tilePx) + 0.5;
        ctx.moveTo(lx, Math.round(h / 2 + (cam.cy - maxY - 0.5) * tilePx));
        ctx.lineTo(lx, Math.round(h / 2 + (cam.cy - (minY - 1) - 0.5) * tilePx));
      }
      for (let y = minY - 1; y <= maxY; y++) {
        const ly = Math.round(h / 2 + (cam.cy - y - 0.5) * tilePx) + 0.5;
        ctx.moveTo(Math.round(w / 2 + (minX - cam.cx - 0.5) * tilePx), ly);
        ctx.lineTo(Math.round(w / 2 + (maxX + 1 - cam.cx - 0.5) * tilePx), ly);
      }
      ctx.stroke();
    }

    drawOverlays(tilePx, minX, maxX, minY, maxY);
  }

  function drawOverlays(tilePx, minX, maxX, minY, maxY) {
    if (!scene) return;
    // Map border
    const [bx0, by0] = tileToScreen(1, scene.height);
    ctx.strokeStyle = "rgba(143, 180, 255, 0.45)";
    ctx.lineWidth = 1;
    ctx.strokeRect(Math.round(bx0) + 0.5, Math.round(by0) + 0.5, Math.round(scene.width * tilePx), Math.round(scene.height * tilePx));

    // Search hit highlights
    if (searchHits.length > 0) {
      ctx.strokeStyle = "#38bdf8";
      ctx.fillStyle = "rgba(56, 189, 248, 0.25)";
      ctx.lineWidth = 2;
      for (const hit of searchHits) {
        if (hit.z !== scene.z_level) continue;
        if (minX !== undefined && (hit.x < minX || hit.x > maxX || hit.y < minY || hit.y > maxY)) continue;
        const [hx, hy] = tileToScreen(hit.x, hit.y);
        const s = Math.max(4, Math.round(tilePx));
        ctx.fillRect(Math.round(hx), Math.round(hy), s, s);
        ctx.strokeRect(Math.round(hx), Math.round(hy), s, s);
      }
    }

    // Hovered tile outline
    if (hoveredTile) {
      const [hx, hy] = tileToScreen(hoveredTile.x, hoveredTile.y);
      ctx.strokeStyle = "rgba(255, 255, 255, 0.55)";
      ctx.lineWidth = 1;
      ctx.strokeRect(Math.round(hx) + 0.5, Math.round(hy) + 0.5, Math.max(2, Math.round(tilePx) - 1), Math.max(2, Math.round(tilePx) - 1));
    }

    // Selected tile outline
    if (selectedTile && selectedTile.z === scene.z_level) {
      const [sx, sy] = tileToScreen(selectedTile.x, selectedTile.y);
      ctx.strokeStyle = "#f59e0b";
      ctx.lineWidth = 2;
      ctx.strokeRect(Math.round(sx) + 1, Math.round(sy) + 1, Math.max(4, Math.round(tilePx) - 2), Math.max(4, Math.round(tilePx) - 2));
    }

    // Crisp target ring for focusTarget navigation from DM code
    if (focusRing && focusRing.z === scene.z_level) {
      const [fx, fy] = tileToScreen(focusRing.x, focusRing.y);
      const cx = fx + tilePx / 2;
      const cy = fy + tilePx / 2;
      const baseR = Math.max(14, tilePx * 0.72);
      const age = performance.now() - focusRing.startedAt;

      ctx.save();
      // Pulsing outer wave for the first 2.6 seconds
      if (age < 2600) {
        const phase = (age % 900) / 900;
        const pulseR = baseR + phase * Math.max(18, tilePx * 0.85);
        ctx.strokeStyle = "rgba(56, 189, 248, " + (0.85 * (1 - phase)).toFixed(3) + ")";
        ctx.lineWidth = 2;
        ctx.beginPath();
        ctx.arc(cx, cy, pulseR, 0, Math.PI * 2);
        ctx.stroke();
      }

      // Crisp inner reticle ring + 4 cardinal ticks
      ctx.strokeStyle = "#38bdf8";
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.arc(cx, cy, baseR, 0, Math.PI * 2);
      ctx.stroke();

      const tickIn = baseR - 4;
      const tickOut = baseR + 6;
      ctx.beginPath();
      ctx.moveTo(cx, cy - tickOut); ctx.lineTo(cx, cy - tickIn);
      ctx.moveTo(cx, cy + tickIn); ctx.lineTo(cx, cy + tickOut);
      ctx.moveTo(cx - tickOut, cy); ctx.lineTo(cx - tickIn, cy);
      ctx.moveTo(cx + tickIn, cy); ctx.lineTo(cx + tickOut, cy);
      ctx.stroke();
      ctx.restore();
    }
  }

  function renderMinimap() {
    if (!scene || !minimapImg || miniDock.classList.contains("hidden")) return;
    const maxDim = 188;
    const scale = Math.min(maxDim / scene.width, maxDim / scene.height, 4);
    const mw = Math.max(32, Math.round(scene.width * scale));
    const mh = Math.max(32, Math.round(scene.height * scale));
    if (miniCanvas.width !== mw || miniCanvas.height !== mh) {
      miniCanvas.width = mw;
      miniCanvas.height = mh;
    }
    miniCtx.imageSmoothingEnabled = false;
    miniCtx.drawImage(minimapImg, 0, 0, mw, mh);

    // Draw search pins on minimap
    if (searchHits.length > 0) {
      miniCtx.fillStyle = "#38bdf8";
      for (const hit of searchHits) {
        if (hit.z !== scene.z_level) continue;
        const mx = ((hit.x - 0.5) / scene.width) * mw;
        const my = ((scene.height - hit.y + 0.5) / scene.height) * mh;
        miniCtx.fillRect(Math.round(mx - 1.5), Math.round(my - 1.5), 3, 3);
      }
    }

    // Draw focus target ring on minimap
    if (focusRing && focusRing.z === scene.z_level) {
      const fx = ((focusRing.x - 0.5) / scene.width) * mw;
      const fy = ((scene.height - focusRing.y + 0.5) / scene.height) * mh;
      miniCtx.strokeStyle = "#38bdf8";
      miniCtx.lineWidth = 1.5;
      miniCtx.beginPath();
      miniCtx.arc(fx, fy, 4, 0, Math.PI * 2);
      miniCtx.stroke();
    }

    // Draw live camera viewport rectangle
    const visCols = stage.clientWidth / cam.tilePx;
    const visRows = stage.clientHeight / cam.tilePx;
    const rx = ((cam.cx - visCols / 2 - 0.5) / scene.width) * mw;
    const ry = ((scene.height - (cam.cy + visRows / 2) + 0.5) / scene.height) * mh;
    const rw = (visCols / scene.width) * mw;
    const rh = (visRows / scene.height) * mh;
    miniCtx.strokeStyle = "#f59e0b";
    miniCtx.lineWidth = 1.5;
    miniCtx.strokeRect(rx, ry, rw, rh);
  }

  function renderPrefabThumb(prefab) {
    const c = document.createElement("canvas");
    c.width = 32;
    c.height = 32;
    c.className = "prefab-thumb";
    const tctx = c.getContext("2d");
    tctx.imageSmoothingEnabled = false;
    const draw = resolveSpriteDraw(prefab);
    if (draw) {
      const tinted = draw.tint ? getTintedCanvas(draw) : null;
      const scale = Math.min(32 / draw.sw, 32 / draw.sh);
      const dw = Math.max(1, Math.round(draw.sw * scale));
      const dh = Math.max(1, Math.round(draw.sh * scale));
      const dx = Math.floor((32 - dw) / 2);
      const dy = Math.floor((32 - dh) / 2);
      if (tinted) {
        tctx.drawImage(tinted, 0, 0, draw.sw, draw.sh, dx, dy, dw, dh);
      } else {
        tctx.drawImage(draw.img, draw.sx, draw.sy, draw.sw, draw.sh, dx, dy, dw, dh);
      }
    } else {
      tctx.fillStyle = fallbackColorForPrefab(prefab);
      tctx.fillRect(6, 6, 20, 20);
    }
    return c;
  }

  function resetDraftState() {
    draftTileKey = null;
    draftStack = null;
    draftDirty = false;
    draftSaving = false;
  }

  function clonePrefabsToDraft(prefabs) {
    return (prefabs || []).map((p) => ({
      path: p.path,
      kind: p.kind || inferKindFromPath(p.path),
      vars: (p.vars || []).map((v) => ({ key: String(v.key), value: String(v.value) })),
      _preview: { ...p }
    }));
  }

  function getDirValue(entry) {
    const dirVar = (entry.vars || []).find((v) => v.key === "dir");
    if (dirVar) {
      const parsed = Number.parseInt(dirVar.value, 10);
      if (Number.isFinite(parsed)) return parsed;
    }
    return entry._preview?.dir || 2;
  }

  function setDirOnEntry(entry, newDir) {
    const existing = entry.vars.find((v) => v.key === "dir");
    if (existing) {
      existing.value = String(newDir);
    } else {
      entry.vars.push({ key: "dir", value: String(newDir) });
    }
    if (entry._preview) {
      entry._preview = { ...entry._preview, dir: newDir };
    }
    draftDirty = true;
  }

  function showTileInspector(x, y, z, fallbackTileDto) {
    if (fallbackTileDto) {
      lastTileDto = fallbackTileDto;
    }
    const tileKey = x + "," + y + "," + z;
    let keyStr = fallbackTileDto?.key || "";
    let sourcePrefabs = null;

    if (scene && scene.grid && scene.grid.length > 0 && z === scene.z_level) {
      const kidx = scene.grid[(y - 1) * scene.width + (x - 1)];
      if (kidx >= 0 && scene.keys[kidx]) {
        keyStr = scene.keys[kidx].key;
        sourcePrefabs = scene.keys[kidx].prefabs;
      }
    }
    if (!sourcePrefabs && fallbackTileDto?.prefabs) {
      sourcePrefabs = fallbackTileDto.prefabs;
    }

    if (draftTileKey !== tileKey || !draftStack) {
      draftTileKey = tileKey;
      draftStack = clonePrefabsToDraft(sourcePrefabs || []);
      draftDirty = false;
      draftSaving = false;
    }

    renderTileInspectorDom(x, y, z, keyStr, sourcePrefabs || []);
  }

  function renderTileInspectorDom(x, y, z, keyStr, originalPrefabs) {
    inspectorBody.innerHTML = "";

    const head = document.createElement("div");
    head.className = "section-title";
    head.textContent = fmt("tileHeader", { x, y, z, key: keyStr || "none" });
    inspectorBody.appendChild(head);

    if (!draftStack || draftStack.length === 0) {
      const empty = document.createElement("div");
      empty.style.color = "var(--muted)";
      empty.textContent = "\u2014";
      inspectorBody.appendChild(empty);
      return;
    }

    // Collapsible "Edit Tile (Lossless)" control bar
    const drawer = document.createElement("details");
    drawer.className = "edit-drawer";
    drawer.open = editDrawerOpen;
    drawer.addEventListener("toggle", () => {
      if (editDrawerOpen !== drawer.open) {
        editDrawerOpen = drawer.open;
        renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
      }
    });

    const summary = document.createElement("summary");
    const sumLeft = document.createElement("span");
    sumLeft.textContent = "Edit Tile (Lossless)";
    summary.appendChild(sumLeft);
    if (draftDirty) {
      const dirtyPill = document.createElement("span");
      dirtyPill.className = "dirty-pill";
      dirtyPill.textContent = "Modified";
      summary.appendChild(dirtyPill);
    }
    drawer.appendChild(summary);

    const editBody = document.createElement("div");
    editBody.className = "edit-body";

    // Row 1: Add Obj Path
    const addObjRow = document.createElement("div");
    addObjRow.className = "edit-row";
    const addObjInput = document.createElement("input");
    addObjInput.type = "text";
    addObjInput.placeholder = "/obj/structure/table";
    const btnAddObj = document.createElement("button");
    btnAddObj.textContent = "+ Add Obj";
    btnAddObj.onclick = () => {
      const p = addObjInput.value.trim();
      if (!p.startsWith("/")) {
        showToast("Path must start with '/' (e.g. /obj/... or /mob/...)", "error");
        return;
      }
      const kind = inferKindFromPath(p);
      if (kind === "turf" || kind === "area") {
        showToast("Use Replace Turf for /turf paths (tile must have exactly 1 turf & 1 area).", "error");
        return;
      }
      const newEntry = {
        path: p,
        kind,
        vars: [],
        _preview: { path: p, kind, dir: 2, layer: 3, plane: 0, vars: [] }
      };
      // Insert right before turf (canonical DMM ordering: objs/mobs -> turf -> area)
      const turfIdx = draftStack.findIndex((it) => it.kind === "turf");
      if (turfIdx >= 0) {
        draftStack.splice(turfIdx, 0, newEntry);
      } else {
        draftStack.unshift(newEntry);
      }
      draftDirty = true;
      renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
    };
    addObjInput.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") btnAddObj.click();
    });
    addObjRow.appendChild(addObjInput);
    addObjRow.appendChild(btnAddObj);
    editBody.appendChild(addObjRow);

    // Row 2: Replace Turf
    const currentTurf = draftStack.find((it) => it.kind === "turf");
    const turfRow = document.createElement("div");
    turfRow.className = "edit-row";
    const turfInput = document.createElement("input");
    turfInput.type = "text";
    turfInput.value = currentTurf ? currentTurf.path : "/turf/open/floor/iron";
    turfInput.placeholder = "/turf/open/floor/...";
    const btnReplaceTurf = document.createElement("button");
    btnReplaceTurf.textContent = "Replace Turf";
    btnReplaceTurf.onclick = () => {
      const p = turfInput.value.trim();
      if (inferKindFromPath(p) !== "turf") {
        showToast("Turf path must start with '/turf'.", "error");
        return;
      }
      const idx = draftStack.findIndex((it) => it.kind === "turf");
      const replacement = {
        path: p,
        kind: "turf",
        vars: [],
        _preview: { path: p, kind: "turf", dir: 2, layer: 2, plane: 0, vars: [] }
      };
      if (idx >= 0) {
        draftStack[idx] = replacement;
      } else {
        const areaIdx = draftStack.findIndex((it) => it.kind === "area");
        if (areaIdx >= 0) draftStack.splice(areaIdx, 0, replacement);
        else draftStack.push(replacement);
      }
      draftDirty = true;
      renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
    };
    turfInput.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") btnReplaceTurf.click();
    });
    turfRow.appendChild(turfInput);
    turfRow.appendChild(btnReplaceTurf);
    editBody.appendChild(turfRow);

    // Row 3: Save Tile to .dmm + Reset + Hot Reload
    const actionsRow = document.createElement("div");
    actionsRow.className = "edit-actions";

    const btnSaveTile = document.createElement("button");
    btnSaveTile.className = "primary";
    btnSaveTile.textContent = draftSaving ? "Saving..." : "Save Tile to .dmm";
    btnSaveTile.disabled = draftSaving;
    btnSaveTile.onclick = () => {
      const turfs = draftStack.filter((it) => inferKindFromPath(it.path) === "turf").length;
      const areas = draftStack.filter((it) => inferKindFromPath(it.path) === "area").length;
      if (turfs !== 1 || areas !== 1) {
        showToast("Tile stack must contain exactly one /turf and one /area.", "error");
        return;
      }
      for (const entry of draftStack) {
        if (!entry.path || !entry.path.trim().startsWith("/")) {
          showToast("Invalid prefab path: " + entry.path, "error");
          return;
        }
        for (const v of entry.vars || []) {
          if (!isValidDmIdent(v.key.trim())) {
            showToast("Invalid DM variable name: '" + v.key + "'", "error");
            return;
          }
          if (!String(v.value ?? "").trim()) {
            showToast("Empty value for variable '" + v.key + "'", "error");
            return;
          }
        }
      }
      draftSaving = true;
      btnSaveTile.disabled = true;
      btnSaveTile.textContent = "Saving...";
      const payloadStack = draftStack.map((entry) => ({
        path: entry.path.trim(),
        kind: inferKindFromPath(entry.path.trim()),
        vars: (entry.vars || []).map((v) => ({
          key: v.key.trim(),
          value: String(v.value).trim()
        }))
      }));
      vscode.postMessage({ type: "saveTile", x, y, z, stack: payloadStack });
    };

    const btnResetTile = document.createElement("button");
    btnResetTile.textContent = "Reset";
    btnResetTile.disabled = !draftDirty || draftSaving;
    btnResetTile.onclick = () => {
      draftStack = clonePrefabsToDraft(originalPrefabs);
      draftDirty = false;
      renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
    };

    const btnHotReload = document.createElement("button");
    btnHotReload.textContent = "Hot Reload";
    btnHotReload.title = "Invoke DMRun Hot Reload on running server";
    btnHotReload.onclick = () => {
      vscode.postMessage({ type: "hotReload" });
    };

    actionsRow.appendChild(btnSaveTile);
    actionsRow.appendChild(btnResetTile);
    actionsRow.appendChild(btnHotReload);
    editBody.appendChild(actionsRow);

    drawer.appendChild(editBody);
    inspectorBody.appendChild(drawer);

    // Render prefab stack cards
    draftStack.forEach((entry, idx) => {
      const p = entry._preview || entry;
      const card = document.createElement("div");
      card.className = "prefab";
      card.appendChild(renderPrefabThumb(p));

      const body = document.createElement("div");
      body.className = "prefab-body";

      const ph = document.createElement("div");
      ph.className = "prefab-head";
      const a = document.createElement("span");
      a.className = "prefab-path";
      a.textContent = entry.path;
      a.title = fmt("gotoTip");
      a.onclick = () => vscode.postMessage({ type: "gotoType", path: entry.path });
      const kp = document.createElement("span");
      kp.className = "kind-pill";
      kp.textContent = entry.kind;
      ph.appendChild(a);
      ph.appendChild(kp);
      body.appendChild(ph);

      const meta = document.createElement("div");
      meta.className = "prefab-meta";
      if (p.icon) {
        const iconLabel = document.createElement("span");
        iconLabel.textContent = p.icon + (p.icon_state ? " [" + p.icon_state + "]" : "");
        meta.appendChild(iconLabel);
        const editBtn = document.createElement("button");
        editBtn.className = "mini-btn";
        editBtn.textContent = fmt("openDmi");
        editBtn.onclick = () => vscode.postMessage({ type: "openDmi", icon: p.icon });
        meta.appendChild(editBtn);
      }
      if (typeof p.layer === "number") {
        const lp = document.createElement("span");
        lp.textContent = "L=" + p.layer + " P=" + (p.plane || 0) + " D=" + getDirValue(entry);
        meta.appendChild(lp);
      }
      if (meta.childNodes.length > 0) {
        body.appendChild(meta);
      }

      if (!editDrawerOpen) {
        if (entry.vars && entry.vars.length) {
          const vs = document.createElement("div");
          vs.className = "vars";
          vs.textContent = entry.vars.map((v) => v.key + " = " + v.value).join("; ");
          body.appendChild(vs);
        }
      } else {
        // Inline quick-edit bar for this prefab
        const editBar = document.createElement("div");
        editBar.className = "prefab-edit-bar";

        // Dir (1/2/4/8) + Remove Object
        const dirStrip = document.createElement("div");
        dirStrip.className = "dir-strip";
        const curDir = getDirValue(entry);
        if (entry.kind !== "area") {
          for (const dOpt of QUICK_DIRS) {
            const db = document.createElement("button");
            db.className = "mini-btn" + (curDir === dOpt.dir ? " active" : "");
            db.textContent = dOpt.label;
            db.title = "Set dir = " + dOpt.dir;
            db.onclick = () => {
              setDirOnEntry(entry, dOpt.dir);
              renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
            };
            dirStrip.appendChild(db);
          }
        }
        if (entry.kind !== "turf" && entry.kind !== "area") {
          const spacer = document.createElement("span");
          spacer.style.flex = "1";
          dirStrip.appendChild(spacer);
          const rmBtn = document.createElement("button");
          rmBtn.className = "mini-btn danger";
          rmBtn.textContent = "Remove";
          rmBtn.title = "Remove this prefab from tile";
          rmBtn.onclick = () => {
            draftStack.splice(idx, 1);
            draftDirty = true;
            renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
          };
          dirStrip.appendChild(rmBtn);
        }
        if (dirStrip.childNodes.length > 0) {
          editBar.appendChild(dirStrip);
        }

        // Editable var rows
        (entry.vars || []).forEach((v, vIdx) => {
          const vr = document.createElement("div");
          vr.className = "var-edit-row";
          const kSpan = document.createElement("span");
          kSpan.className = "var-key-tag";
          kSpan.textContent = v.key;
          kSpan.title = v.key;
          const eqSpan = document.createElement("span");
          eqSpan.textContent = "=";
          const valInput = document.createElement("input");
          valInput.type = "text";
          valInput.value = v.value;
          valInput.onchange = () => {
            v.value = valInput.value.trim();
            if (v.key === "dir") {
              const parsed = Number.parseInt(v.value, 10);
              if (Number.isFinite(parsed) && entry._preview) {
                entry._preview = { ...entry._preview, dir: parsed };
              }
            } else if (v.key === "icon_state" && entry._preview) {
              entry._preview = { ...entry._preview, icon_state: v.value.replace(/^["']|["']$/g, "") };
            }
            draftDirty = true;
            renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
          };
          const delVarBtn = document.createElement("button");
          delVarBtn.className = "mini-btn danger";
          delVarBtn.textContent = "\xD7";
          delVarBtn.title = "Delete var '" + v.key + "'";
          delVarBtn.onclick = () => {
            entry.vars.splice(vIdx, 1);
            draftDirty = true;
            renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
          };
          vr.appendChild(kSpan);
          vr.appendChild(eqSpan);
          vr.appendChild(valInput);
          vr.appendChild(delVarBtn);
          editBar.appendChild(vr);
        });

        // Add / Set var row
        const addVarRow = document.createElement("div");
        addVarRow.className = "var-add-row";
        const newKey = document.createElement("input");
        newKey.type = "text";
        newKey.placeholder = "var key";
        newKey.style.width = "76px";
        const newVal = document.createElement("input");
        newVal.type = "text";
        newVal.placeholder = 'value (e.g. "Door" or 4)';
        newVal.style.flex = "1";
        const btnAddVar = document.createElement("button");
        btnAddVar.className = "mini-btn";
        btnAddVar.textContent = "+ Var";
        btnAddVar.onclick = () => {
          const k = newKey.value.trim();
          const val = newVal.value.trim();
          if (!isValidDmIdent(k)) {
            showToast("Invalid DM var name: '" + k + "'", "error");
            return;
          }
          if (!val) {
            showToast("Enter a DM literal value for '" + k + "'.", "error");
            return;
          }
          const existing = entry.vars.find((item) => item.key === k);
          if (existing) {
            existing.value = val;
          } else {
            entry.vars.push({ key: k, value: val });
          }
          if (k === "dir") {
            const parsed = Number.parseInt(val, 10);
            if (Number.isFinite(parsed) && entry._preview) {
              entry._preview = { ...entry._preview, dir: parsed };
            }
          }
          draftDirty = true;
          renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
        };
        newVal.addEventListener("keydown", (ev) => {
          if (ev.key === "Enter") btnAddVar.click();
        });
        addVarRow.appendChild(newKey);
        addVarRow.appendChild(newVal);
        addVarRow.appendChild(btnAddVar);
        editBar.appendChild(addVarRow);

        body.appendChild(editBar);
      }

      card.appendChild(body);
      inspectorBody.appendChild(card);
    });
  }

  function refreshSelectedInspector() {
    if (selectedTile && scene && selectedTile.z === scene.z_level && scene.grid && scene.grid.length > 0 && !draftDirty) {
      resetDraftState();
      showTileInspector(selectedTile.x, selectedTile.y, selectedTile.z);
    }
  }

  function zoomAt(factor, clientX, clientY) {
    if (!scene) return;
    const rect = canvas.getBoundingClientRect();
    const px = clientX !== undefined ? clientX - rect.left : rect.width / 2;
    const py = clientY !== undefined ? clientY - rect.top : rect.height / 2;
    const worldX = (px - rect.width / 2) / cam.tilePx + cam.cx;
    const worldY = cam.cy - (py - rect.height / 2) / cam.tilePx;
    const nextPx = Math.max(3, Math.min(128, cam.tilePx * factor));
    cam.tilePx = nextPx;
    cam.cx = worldX - (px - rect.width / 2) / cam.tilePx;
    cam.cy = worldY + (py - rect.height / 2) / cam.tilePx;
    updateZoomLabel();
    requestRender();
  }

  canvas.addEventListener("wheel", (e) => {
    e.preventDefault();
    const factor = e.deltaY < 0 ? 1.22 : 1 / 1.22;
    zoomAt(factor, e.clientX, e.clientY);
  }, { passive: false });

  canvas.addEventListener("contextmenu", (e) => e.preventDefault());

  canvas.addEventListener("mousedown", (e) => {
    if (!scene) return;
    const isPanGesture = e.button === 1 || e.button === 2 || panTool || spaceDown || e.shiftKey;
    if (isPanGesture) {
      dragging = { startX: e.clientX, startY: e.clientY, origCx: cam.cx, origCy: cam.cy, moved: false };
      canvas.classList.add("dragging");
      return;
    }
    if (e.button === 0) {
      dragging = { startX: e.clientX, startY: e.clientY, origCx: cam.cx, origCy: cam.cy, moved: false, clickInspect: true };
    }
  });

  window.addEventListener("mousemove", (e) => {
    if (dragging) {
      const dx = e.clientX - dragging.startX;
      const dy = e.clientY - dragging.startY;
      if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
        dragging.moved = true;
        canvas.classList.add("dragging");
      }
      if (dragging.moved) {
        cam.cx = dragging.origCx - dx / cam.tilePx;
        cam.cy = dragging.origCy + dy / cam.tilePx;
        requestRender();
      }
      return;
    }
    if (miniDragging) {
      jumpFromMinimap(e);
      return;
    }
    const tile = screenToTile(e.clientX, e.clientY);
    if (tile?.x !== hoveredTile?.x || tile?.y !== hoveredTile?.y) {
      hoveredTile = tile;
      if (tile && scene) {
        coordHud.textContent = "(" + tile.x + ", " + tile.y + ", " + scene.z_level + ")";
      }
      requestRender();
    }
  });

  window.addEventListener("mouseup", (e) => {
    if (miniDragging) {
      miniDragging = false;
    }
    if (!dragging) return;
    const wasClick = dragging.clickInspect && !dragging.moved;
    dragging = null;
    canvas.classList.remove("dragging");
    if (wasClick) {
      const tile = screenToTile(e.clientX, e.clientY);
      if (tile && scene) {
        selectedTile = { x: tile.x, y: tile.y, z: scene.z_level };
        focusRing = null;
        resetDraftState();
        requestRender();
        if (scene.grid && scene.grid.length > 0) {
          showTileInspector(tile.x, tile.y, scene.z_level);
        } else {
          vscode.postMessage({ type: "inspectTile", x: tile.x, y: tile.y, z: scene.z_level });
        }
      }
    }
  });

  window.addEventListener("keydown", (e) => {
    const tag = document.activeElement?.tagName;
    if (e.code === "Space" && tag !== "INPUT" && tag !== "TEXTAREA") {
      spaceDown = true;
      canvas.classList.add("panning");
    }
  });
  window.addEventListener("keyup", (e) => {
    if (e.code === "Space") {
      spaceDown = false;
      if (!panTool) canvas.classList.remove("panning");
    }
  });

  function jumpFromMinimap(e) {
    if (!scene) return;
    const rect = miniCanvas.getBoundingClientRect();
    const u = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    const v = Math.max(0, Math.min(1, (e.clientY - rect.top) / rect.height));
    cam.cx = 1 + u * (scene.width - 1);
    cam.cy = scene.height - v * (scene.height - 1);
    requestRender();
  }
  miniCanvas.addEventListener("mousedown", (e) => {
    miniDragging = true;
    jumpFromMinimap(e);
  });

  // Toolbar controls
  document.getElementById("btnZoomIn").onclick = () => zoomAt(1.35);
  document.getElementById("btnZoomOut").onclick = () => zoomAt(1 / 1.35);
  document.getElementById("btnReset1x").onclick = () => centerAt1x();
  document.getElementById("btnFit").onclick = () => fitMapToView();
  btnPan.onclick = () => {
    panTool = !panTool;
    btnPan.classList.toggle("active", panTool);
    canvas.classList.toggle("panning", panTool);
  };
  btnMinimap.onclick = () => {
    const shown = miniDock.classList.toggle("hidden");
    btnMinimap.classList.toggle("active", !shown);
    requestRender();
  };
  zSelect.onchange = () => {
    vscode.postMessage({ type: "selectZ", z: Number(zSelect.value) });
  };
  document.getElementById("btnTopHotReload").onclick = () => {
    vscode.postMessage({ type: "hotReload" });
  };
  document.getElementById("btnOpenText").onclick = () => {
    vscode.postMessage({ type: "openText" });
  };

  // Layer toggles
  const bindLayer = (el, key) => {
    el.onchange = () => {
      layers[key] = el.checked;
      requestRender();
    };
  };
  bindLayer(chkArea, "area");
  bindLayer(chkTurf, "turf");
  bindLayer(chkObj, "obj");
  bindLayer(chkMob, "mob");
  bindLayer(chkHelper, "helper");
  bindLayer(chkGrid, "grid");

  // Search
  const runSearch = () => {
    const q = searchInput.value.trim();
    btnClearSearch.style.display = q ? "" : "none";
    if (!q) {
      searchHits = [];
      requestRender();
      return;
    }
    vscode.postMessage({ type: "search", query: q });
  };
  document.getElementById("btnSearch").onclick = runSearch;
  btnClearSearch.onclick = () => {
    searchInput.value = "";
    btnClearSearch.style.display = "none";
    searchHits = [];
    requestRender();
    inspectorBody.innerHTML = '<div style="color:var(--muted)">' + fmt("clickHint") + '</div>';
  };
  searchInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") runSearch();
  });

  function decodeBase64Image(b64) {
    return new Promise((resolve) => {
      const img = new Image();
      img.onload = () => resolve(img);
      img.onerror = () => resolve(null);
      img.src = "data:image/png;base64," + b64;
    });
  }

  window.addEventListener("message", async (event) => {
    const msg = event.data;
    if (!msg) return;

    if (msg.type === "scene") {
      activeGen = msg.gen || 0;
      scene = msg.scene;
      scene._sortedKeys = (scene.keys || []).map((k) => sortKeyPrefabs(k.prefabs || []));
      if (!msg.preserveCamera) {
        selectedTile = null;
        resetDraftState();
      }

      dimInfo.textContent = scene.width + "\xD7" + scene.height + " (" + scene.z_levels.length + " z)";
      countInfo.textContent = fmt("counts", { turfs: scene.turfs, objs: scene.objs, mobs: scene.mobs });
      if (scene.dmi_paths && scene.dmi_paths.length > 0) {
        spriteInfo.className = "badge";
        spriteInfo.textContent = fmt("spritesProgress", { loaded: 0, total: scene.dmi_paths.length });
      } else if (!scene.dme_path) {
        spriteInfo.className = "badge warn";
        spriteInfo.textContent = fmt("noDme");
      } else {
        spriteInfo.className = "badge ok";
        spriteInfo.textContent = fmt("spritesReady", { total: 0 });
      }

      zSelect.innerHTML = "";
      for (const z of scene.z_levels || [1]) {
        const opt = document.createElement("option");
        opt.value = String(z);
        opt.textContent = "z=" + z;
        if (z === scene.z_level) opt.selected = true;
        zSelect.appendChild(opt);
      }

      legendBox.innerHTML = "";
      for (const item of scene.legend || []) {
        const el = document.createElement("span");
        el.className = "legend-item";
        el.innerHTML = '<span class="swatch" style="background:' + item.color + '"></span>' + item.label + ' (' + item.count + ')';
        legendBox.appendChild(el);
      }

      if (scene.minimap_png_base64) {
        minimapImg = await decodeBase64Image(scene.minimap_png_base64);
      }

      const targetToFocus = msg.focusTarget || (pendingFocus && (pendingFocus.z || scene.z_level) === scene.z_level ? pendingFocus : null);
      if (targetToFocus) {
        pendingFocus = null;
        applyFocusTarget(targetToFocus);
      } else if (msg.preserveCamera) {
        if (msg.selectTile) {
          selectedTile = { x: msg.selectTile.x, y: msg.selectTile.y, z: scene.z_level };
          resetDraftState();
          showTileInspector(selectedTile.x, selectedTile.y, scene.z_level);
        }
        requestRender();
      } else {
        // Small maps fit nicely on screen; huge maps open centered at 1x on suggested_center!
        if (scene.width <= 48 && scene.height <= 48) {
          fitMapToView();
        } else {
          centerAt1x();
        }
        requestRender();
      }
    } else if (msg.type === "focusTile") {
      if (msg.target) {
        applyFocusTarget(msg.target);
      }
    } else if (msg.type === "dmiBatch") {
      if (msg.gen !== activeGen) return;
      const bundles = msg.bundles || [];
      await Promise.all(bundles.map(async (b) => {
        if (!b.ok || !b.png_base64 || !b.meta) return;
        const img = await decodeBase64Image(b.png_base64);
        if (!img) return;
        const stateMap = new Map();
        for (const st of b.meta.states || []) {
          if (!stateMap.has(st.name)) {
            stateMap.set(st.name, st);
          }
        }
        dmiSheets.set(b.path, { img, meta: b.meta, stateMap });
      }));
      if (msg.loaded >= msg.total) {
        spriteInfo.className = "badge ok";
        spriteInfo.textContent = fmt("spritesReady", { total: dmiSheets.size });
      } else {
        spriteInfo.className = "badge";
        spriteInfo.textContent = fmt("spritesProgress", { loaded: msg.loaded, total: msg.total });
      }
      requestRender();
      refreshSelectedInspector();
    } else if (msg.type === "gagsBatch") {
      if (msg.gen !== activeGen) return;
      await Promise.all((msg.items || []).map(async (it) => {
        const img = await decodeBase64Image(it.png_base64);
        if (img) gagsSprites.set(it.key, img);
      }));
      requestRender();
      refreshSelectedInspector();
    } else if (msg.type === "tile") {
      const t = msg.tile;
      resetDraftState();
      showTileInspector(t.x, t.y, t.z, t);
    } else if (msg.type === "tileSaved") {
      draftSaving = false;
      if (msg.ok) {
        draftDirty = false;
        const r = msg.result || {};
        const kb = typeof r.bytes === "number" ? " (" + (r.bytes / 1024).toFixed(1) + " KiB)" : "";
        showToast("Saved tile (" + msg.x + ", " + msg.y + ", " + msg.z + ")" + kb, "ok");
      } else {
        showToast("Save failed: " + (msg.error || "Unknown error"), "error");
        if (selectedTile) {
          renderTileInspectorDom(
            selectedTile.x,
            selectedTile.y,
            selectedTile.z,
            lastTileDto?.key || "",
            lastTileDto?.prefabs || []
          );
        }
      }
    } else if (msg.type === "toast") {
      showToast(String(msg.text || ""), msg.level === "error" ? "error" : "ok");
    } else if (msg.type === "searchResult") {
      const r = msg.result;
      inspectorBody.innerHTML = "";
      searchHits = r?.matches || [];
      requestRender();
      if (!r) return;
      const head = document.createElement("div");
      head.className = "section-title";
      head.textContent = fmt("searchHeader", { query: r.query, count: r.total_matches });
      inspectorBody.appendChild(head);
      for (const m of r.matches || []) {
        const row = document.createElement("div");
        row.className = "match-row";
        row.textContent = "(" + m.x + "," + m.y + "," + m.z + ") " + m.path;
        row.onclick = () => {
          applyFocusTarget({ x: m.x, y: m.y, z: m.z, label: m.path });
        };
        inspectorBody.appendChild(row);
      }
    } else if (msg.type === "error") {
      inspectorBody.innerHTML = '<div style="color:#f48771">' + fmt("errorPrefix") + msg.message + '</div>';
    }
  });

  resizeCanvas();
  vscode.postMessage({ type: "ready" });
})();
</script>
</body>
</html>`}function escapeHtml(s){return s.replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;")}var vscode4=__toESM(require("vscode")),crypto3=__toESM(require("crypto")),activeSession=null;async function openCallGraphPanel(fetchGraph,onJumpToLocation){let initialDepth=activeSession?.depth??1,initialGraph=null;try{initialGraph=await fetchGraph(initialDepth)}catch(err){let msg=err instanceof Error?err.message:String(err);vscode4.window.showErrorMessage(`DMRun Call & Signal Graph failed: ${msg}`);return}if(!initialGraph&&!activeSession){vscode4.window.showInformationMessage("DMRun: No proc, signal, or type found at the cursor for Call & Signal Graph.");return}let panelTitle=`Call Graph: ${initialGraph?.root_label||initialGraph?.root||"Call & Signal Graph"}`;if(activeSession){activeSession.fetchGraph=fetchGraph,activeSession.onJumpToLocation=onJumpToLocation,activeSession.latestGraph=initialGraph,activeSession.panel.title=panelTitle,activeSession.panel.reveal(vscode4.ViewColumn.Beside,!1),activeSession.ready&&activeSession.panel.webview.postMessage({type:"graph",graph:initialGraph,depth:activeSession.depth});return}let panel=vscode4.window.createWebviewPanel("dmrun.callGraph",panelTitle,vscode4.ViewColumn.Beside,{enableScripts:!0,retainContextWhenHidden:!0}),session={panel,ready:!1,depth:initialDepth,latestGraph:initialGraph,fetchGraph,onJumpToLocation};activeSession=session,panel.webview.html=buildCallGraphHtml(panel.webview);let reloadGraph=async depth=>{let clamped=Math.max(1,Math.min(3,Math.round(depth)||1));session.depth=clamped,panel.webview.postMessage({type:"loading",depth:clamped});try{let next=await session.fetchGraph(clamped);if(activeSession!==session)return;session.latestGraph=next,next&&(panel.title=`Call Graph: ${next.root_label||next.root}`),panel.webview.postMessage({type:"graph",graph:next,depth:clamped})}catch(err){if(activeSession!==session)return;panel.webview.postMessage({type:"error",message:err instanceof Error?err.message:String(err)})}},msgSub=panel.webview.onDidReceiveMessage(async raw=>{if(!raw||typeof raw!="object")return;let msg=raw;switch(msg.type){case"ready":session.ready=!0,panel.webview.postMessage({type:"graph",graph:session.latestGraph,depth:session.depth});break;case"setDepth":await reloadGraph(Number(msg.depth)||1);break;case"refresh":await reloadGraph(session.depth);break;case"jump":{let file=String(msg.file??"").trim(),line=Number(msg.line)||1,column=typeof msg.column=="number"?msg.column:void 0;if(file)try{await session.onJumpToLocation(file,line,column)}catch(err){let errMsg=err instanceof Error?err.message:String(err);vscode4.window.showWarningMessage(`DMRun: Failed to open ${file}:${line}: ${errMsg}`)}break}}});panel.onDidDispose(()=>{msgSub.dispose(),activeSession===session&&(activeSession=null)})}function buildCallGraphHtml(webview){let nonce=crypto3.randomBytes(16).toString("hex");return`<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta http-equiv="Content-Security-Policy" content="${["default-src 'none'",`img-src ${webview.cspSource} data:`,"style-src 'unsafe-inline'",`script-src 'nonce-${nonce}'`].join("; ")}" />
<title>DMRun Call &amp; Signal Graph</title>
<style>
  :root {
    --bg: var(--vscode-editor-background, #181a1f);
    --surface: var(--vscode-sideBar-background, #21252b);
    --border: var(--vscode-panel-border, #383c44);
    --fg: var(--vscode-foreground, #dcdfe4);
    --muted: var(--vscode-descriptionForeground, #8b949e);
    --accent: var(--vscode-button-background, #2b67d5);
    --accent-fg: var(--vscode-button-foreground, #ffffff);
    --input-bg: var(--vscode-input-background, #2c313a);
    --input-fg: var(--vscode-input-foreground, #dcdfe4);
    --hover: var(--vscode-list-hoverBackground, rgba(128, 128, 128, 0.16));
    --c-call: #4ea1ff;
    --c-signal: #f59e0b;
    --c-component: #22c55e;
    --c-override: #a855f7;
    --c-proc-ref: #ec4899;
    --c-type: #a855f7;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, -apple-system, sans-serif);
    font-size: 12px;
  }
  .shell {
    display: flex; flex-direction: column; width: 100%; height: 100%;
  }
  .toolbar {
    display: flex; flex-wrap: wrap; align-items: center; gap: 6px;
    padding: 7px 10px;
    background: var(--surface);
    border-bottom: 1px solid var(--border);
  }
  .root-pill {
    display: inline-flex; align-items: center; gap: 6px;
    max-width: 340px; padding: 3px 8px;
    border: 1px solid var(--border); border-radius: 3px;
    background: var(--bg);
    font-family: var(--vscode-editor-font-family, monospace);
    font-weight: 600; font-size: 11.5px;
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .root-dot {
    width: 7px; height: 7px; border-radius: 50%; flex: none;
    background: var(--c-call);
  }
  .trunc-pill {
    display: none; padding: 2px 6px; border-radius: 3px; font-size: 10.5px;
    border: 1px solid rgba(245, 158, 11, 0.5); color: #f59e0b;
    background: rgba(245, 158, 11, 0.08);
  }
  .trunc-pill.show { display: inline-block; }
  .divider {
    width: 1px; height: 18px; background: var(--border); margin: 0 2px;
  }
  .seg-group {
    display: inline-flex; align-items: center; border: 1px solid var(--border);
    border-radius: 3px; overflow: hidden;
  }
  .seg-label {
    padding: 3px 6px; font-size: 11px; color: var(--muted);
    background: var(--bg); border-right: 1px solid var(--border);
  }
  .seg-btn {
    border: 0; border-right: 1px solid var(--border); border-radius: 0;
    padding: 3px 8px; background: transparent; color: var(--fg);
    cursor: pointer; font-size: 11.5px;
  }
  .seg-btn:last-child { border-right: 0; }
  .seg-btn:hover { background: var(--hover); }
  .seg-btn.active { background: var(--accent); color: var(--accent-fg); }

  .filter-chip {
    display: inline-flex; align-items: center; gap: 5px;
    padding: 3px 8px; border-radius: 3px;
    border: 1px solid var(--border); background: var(--bg); color: var(--muted);
    cursor: pointer; user-select: none; font-size: 11px;
  }
  .filter-chip:hover { border-color: var(--fg); color: var(--fg); }
  .filter-chip.active {
    color: var(--fg); border-color: var(--chip-color, var(--accent));
    background: rgba(128, 128, 128, 0.12);
  }
  .chip-dot {
    width: 7px; height: 7px; border-radius: 2px; flex: none;
    background: var(--chip-color, var(--muted));
    opacity: 0.35;
  }
  .filter-chip.active .chip-dot { opacity: 1; }

  .btn {
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--border); border-radius: 3px;
    padding: 3px 8px; font-size: 11.5px; cursor: pointer;
  }
  .btn:hover { border-color: var(--accent); }
  .search-input {
    width: 148px; padding: 3px 7px; font-size: 11.5px;
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--border); border-radius: 3px;
    outline: none;
  }
  .search-input:focus { border-color: var(--accent); }
  .spacer { flex: 1; }

  .stage {
    position: relative; flex: 1; overflow: hidden;
    background-color: var(--bg);
    background-image: radial-gradient(rgba(128, 128, 128, 0.18) 1px, transparent 1px);
    background-size: 20px 20px;
  }
  #graphSvg {
    display: block; width: 100%; height: 100%;
    cursor: grab; user-select: none; -webkit-user-select: none;
  }
  #graphSvg.dragging { cursor: grabbing; }

  .col-header {
    font-size: 10px; font-weight: 600; letter-spacing: 0.06em;
    text-transform: uppercase; fill: var(--muted);
    pointer-events: none;
  }
  .edge-path {
    fill: none; stroke-width: 1.5; opacity: 0.78;
    transition: opacity 0.12s ease, stroke-width 0.12s ease;
  }
  .edge-path.dim { opacity: 0.14; }
  .edge-path.hi { opacity: 1; stroke-width: 2.4; }
  .edge-label-bg {
    fill: var(--surface); stroke: var(--border); stroke-width: 0.8;
    rx: 3; ry: 3;
  }
  .edge-label-text {
    font-size: 9.5px; fill: var(--muted);
    font-family: var(--vscode-editor-font-family, monospace);
    pointer-events: none;
  }
  .node-g {
    cursor: pointer;
    transition: opacity 0.12s ease;
  }
  .node-g.no-loc { cursor: default; }
  .node-g.dim { opacity: 0.22; }
  .node-rect {
    fill: var(--surface); stroke: var(--border); stroke-width: 1;
    rx: 4; ry: 4;
  }
  .node-g:hover .node-rect { stroke: var(--fg); stroke-width: 1.5; }
  .node-g.is-root .node-rect {
    stroke: var(--c-call); stroke-width: 2;
  }
  .node-g.is-match .node-rect {
    stroke: #f59e0b; stroke-width: 2;
  }
  .node-title {
    font-family: var(--vscode-editor-font-family, monospace);
    font-size: 11.5px; font-weight: 600; fill: var(--fg);
    pointer-events: none;
  }
  .node-sub {
    font-family: var(--vscode-editor-font-family, monospace);
    font-size: 10px; fill: var(--muted);
    pointer-events: none;
  }
  .node-badge-text {
    font-size: 8.5px; font-weight: 700; letter-spacing: 0.04em;
    fill: #ffffff; pointer-events: none;
  }

  .tooltip {
    position: absolute; pointer-events: none; z-index: 20;
    display: none; max-width: 360px;
    background: var(--surface); color: var(--fg);
    border: 1px solid var(--border); border-radius: 4px;
    padding: 6px 9px; font-size: 11px; line-height: 1.45;
  }
  .tooltip.show { display: block; }
  .tt-title {
    font-family: var(--vscode-editor-font-family, monospace);
    font-weight: 600; word-break: break-all;
  }
  .tt-meta { color: var(--muted); margin-top: 2px; word-break: break-all; }
  .tt-hint { color: var(--c-call); margin-top: 4px; font-size: 10.5px; }

  .overlay-state {
    position: absolute; inset: 0; display: none;
    align-items: center; justify-content: center;
    background: rgba(0, 0, 0, 0.22); color: var(--muted);
    font-size: 12.5px; pointer-events: none;
  }
  .overlay-state.show { display: flex; }

  .statusbar {
    display: flex; align-items: center; gap: 12px; flex-wrap: wrap;
    padding: 4px 10px; font-size: 11px; color: var(--muted);
    background: var(--surface); border-top: 1px solid var(--border);
  }
  .legend-pair { display: inline-flex; align-items: center; gap: 4px; }
  .legend-line {
    display: inline-block; width: 14px; height: 2px; vertical-align: middle;
  }
</style>
</head>
<body>
<div class="shell">
  <div class="toolbar">
    <div class="root-pill" id="rootLabel" title="">
      <span class="root-dot"></span>
      <span id="rootText">Loading...</span>
    </div>
    <span class="trunc-pill" id="truncBadge">Truncated</span>
    <div class="divider"></div>
    <div class="seg-group" role="group" aria-label="Graph depth">
      <span class="seg-label">Depth</span>
      <button class="seg-btn active" data-depth="1">1</button>
      <button class="seg-btn" data-depth="2">2</button>
      <button class="seg-btn" data-depth="3">3</button>
    </div>
    <div class="divider"></div>
    <button class="filter-chip active" data-edge="call" style="--chip-color:var(--c-call)"><span class="chip-dot"></span>Calls</button>
    <button class="filter-chip active" data-edge="signal" style="--chip-color:var(--c-signal)"><span class="chip-dot"></span>Signals</button>
    <button class="filter-chip active" data-edge="component" style="--chip-color:var(--c-component)"><span class="chip-dot"></span>Components</button>
    <button class="filter-chip active" data-edge="override" style="--chip-color:var(--c-override)"><span class="chip-dot"></span>Overrides</button>
    <button class="filter-chip active" data-edge="proc_ref" style="--chip-color:var(--c-proc-ref)"><span class="chip-dot"></span>PROC_REF</button>
    <span class="spacer"></span>
    <input class="search-input" id="filterInput" type="text" placeholder="Filter nodes..." />
    <button class="btn" id="btnFit" title="Fit graph to view">Fit</button>
    <button class="btn" id="btnRefresh" title="Refresh graph">Refresh</button>
  </div>

  <div class="stage" id="stage">
    <svg id="graphSvg" xmlns="http://www.w3.org/2000/svg">
      <defs id="svgDefs"></defs>
      <g id="viewport">
        <g id="headersLayer"></g>
        <g id="edgesLayer"></g>
        <g id="nodesLayer"></g>
      </g>
    </svg>
    <div class="tooltip" id="tooltip"></div>
    <div class="overlay-state show" id="overlayState">Loading call &amp; signal graph...</div>
  </div>

  <div class="statusbar">
    <span id="statsText">0 nodes \xB7 0 edges</span>
    <span id="zoomText">100%</span>
    <span class="spacer"></span>
    <span class="legend-pair"><span class="legend-line" style="background:var(--c-call)"></span>Call</span>
    <span class="legend-pair"><span class="legend-line" style="border-top:2px dashed var(--c-signal)"></span>Signal</span>
    <span class="legend-pair"><span class="legend-line" style="border-top:2px dotted var(--c-component)"></span>Component</span>
    <span class="legend-pair"><span class="legend-line" style="background:var(--c-override)"></span>Override</span>
    <span class="legend-pair"><span class="legend-line" style="border-top:2px dotted var(--c-proc-ref)"></span>PROC_REF</span>
    <span>Wheel: zoom \xB7 Drag: pan \xB7 Click node: jump to DM</span>
  </div>
</div>

<script nonce="${nonce}">
(function () {
  const SVG_NS = "http://www.w3.org/2000/svg";
  const vscode = acquireVsCodeApi();

  const stage = document.getElementById("stage");
  const svg = document.getElementById("graphSvg");
  const svgDefs = document.getElementById("svgDefs");
  const viewport = document.getElementById("viewport");
  const headersLayer = document.getElementById("headersLayer");
  const edgesLayer = document.getElementById("edgesLayer");
  const nodesLayer = document.getElementById("nodesLayer");
  const rootLabel = document.getElementById("rootLabel");
  const rootText = document.getElementById("rootText");
  const truncBadge = document.getElementById("truncBadge");
  const statsText = document.getElementById("statsText");
  const zoomText = document.getElementById("zoomText");
  const tooltip = document.getElementById("tooltip");
  const overlayState = document.getElementById("overlayState");
  const filterInput = document.getElementById("filterInput");
  const depthBtns = Array.from(document.querySelectorAll(".seg-btn"));
  const filterChips = Array.from(document.querySelectorAll(".filter-chip"));

  const EDGE_STYLE = {
    call:      { color: "#4ea1ff", dash: "",      label: "call" },
    signal:    { color: "#f59e0b", dash: "6 3",   label: "signal" },
    component: { color: "#22c55e", dash: "3 3",   label: "component" },
    override:  { color: "#a855f7", dash: "",      label: "override" },
    proc_ref:  { color: "#ec4899", dash: "2 3",   label: "proc_ref" }
  };

  const NODE_KIND_STYLE = {
    proc:      { color: "#4ea1ff", tag: "PROC" },
    signal:    { color: "#f59e0b", tag: "SIG" },
    component: { color: "#22c55e", tag: "COMP" },
    type:      { color: "#a855f7", tag: "TYPE" }
  };

  const enabledEdges = new Set(["call", "signal", "component", "override", "proc_ref"]);
  let currentGraph = null;
  let currentDepth = 1;
  let searchQuery = "";
  let layoutBounds = { minX: 0, maxX: 300, minY: 0, maxY: 200 };
  let cam = { tx: 40, ty: 40, scale: 1 };
  let dragState = null;

  function svgEl(tag, attrs) {
    const el = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        el.setAttribute(k, String(v));
      }
    }
    return el;
  }

  function buildArrowMarkers() {
    svgDefs.innerHTML = "";
    for (const [kind, st] of Object.entries(EDGE_STYLE)) {
      const marker = svgEl("marker", {
        id: "arrow-" + kind,
        viewBox: "0 0 10 8",
        refX: "9",
        refY: "4",
        markerWidth: "7",
        markerHeight: "7",
        orient: "auto"
      });
      marker.appendChild(svgEl("path", { d: "M 0 0.8 L 9.5 4 L 0 7.2 z", fill: st.color }));
      svgDefs.appendChild(marker);
    }
  }
  buildArrowMarkers();

  function applyTransform() {
    viewport.setAttribute("transform", "translate(" + cam.tx.toFixed(1) + "," + cam.ty.toFixed(1) + ") scale(" + cam.scale.toFixed(4) + ")");
    zoomText.textContent = Math.round(cam.scale * 100) + "%";
  }

  function fitToView() {
    const rect = stage.getBoundingClientRect();
    const w = Math.max(120, rect.width);
    const h = Math.max(120, rect.height);
    const gw = Math.max(1, layoutBounds.maxX - layoutBounds.minX);
    const gh = Math.max(1, layoutBounds.maxY - layoutBounds.minY);
    const pad = 44;
    const scale = Math.max(0.25, Math.min(1.25, Math.min((w - pad * 2) / gw, (h - pad * 2) / gh)));
    cam.scale = scale;
    cam.tx = w / 2 - ((layoutBounds.minX + layoutBounds.maxX) / 2) * scale;
    cam.ty = h / 2 - ((layoutBounds.minY + layoutBounds.maxY) / 2) * scale;
    applyTransform();
  }

  function truncateStr(s, maxLen) {
    if (!s) return "";
    return s.length <= maxLen ? s : s.slice(0, maxLen - 1) + "\u2026";
  }

  function shortFile(file, line) {
    if (!file) return "";
    const norm = String(file).replace(/\\\\/g, "/");
    const parts = norm.split("/");
    const base = parts.length > 2 ? parts.slice(-2).join("/") : norm;
    return line ? base + ":" + line : base;
  }

  function computeLayeredLayout(graph) {
    const nodeById = new Map();
    for (const n of graph.nodes || []) {
      nodeById.set(n.id, n);
    }

    const activeEdges = (graph.edges || []).filter(
      (e) => enabledEdges.has(e.kind) && nodeById.has(e.from) && nodeById.has(e.to)
    );

    const rootId = graph.root;
    const visibleIds = new Set();
    if (nodeById.has(rootId)) {
      visibleIds.add(rootId);
    }
    for (const e of activeEdges) {
      visibleIds.add(e.from);
      visibleIds.add(e.to);
    }
    if (activeEdges.length === 0) {
      for (const n of graph.nodes || []) {
        visibleIds.add(n.id);
      }
    }

    // Build adjacency lists for BFS column placement centered at root (col 0).
    const incomingAdj = new Map();
    const outgoingAdj = new Map();
    for (const id of visibleIds) {
      incomingAdj.set(id, []);
      outgoingAdj.set(id, []);
    }
    for (const e of activeEdges) {
      outgoingAdj.get(e.from)?.push(e.to);
      incomingAdj.get(e.to)?.push(e.from);
    }

    const colOf = new Map();
    if (visibleIds.has(rootId)) {
      colOf.set(rootId, 0);
      // Outgoing BFS -> positive columns (+1, +2, ...)
      const qOut = [rootId];
      while (qOut.length > 0) {
        const cur = qOut.shift();
        const curCol = colOf.get(cur) || 0;
        for (const nxt of outgoingAdj.get(cur) || []) {
          if (!colOf.has(nxt)) {
            colOf.set(nxt, curCol + 1);
            qOut.push(nxt);
          }
        }
      }
      // Incoming BFS -> negative columns (-1, -2, ...)
      const qIn = [rootId];
      while (qIn.length > 0) {
        const cur = qIn.shift();
        const curCol = colOf.get(cur) || 0;
        for (const prev of incomingAdj.get(cur) || []) {
          if (!colOf.has(prev)) {
            colOf.set(prev, curCol - 1);
            qIn.push(prev);
          }
        }
      }
    }

    for (const id of visibleIds) {
      if (!colOf.has(id)) {
        const n = nodeById.get(id);
        if (n?.direction === "root") colOf.set(id, 0);
        else if (n?.direction === "incoming") colOf.set(id, -1);
        else colOf.set(id, 1);
      }
    }

    // Group nodes by column index
    const cols = new Map();
    for (const id of visibleIds) {
      const c = colOf.get(id) ?? 0;
      if (!cols.has(c)) cols.set(c, []);
      cols.get(c).push(nodeById.get(id));
    }

    const kindRank = { proc: 0, type: 1, signal: 2, component: 3 };
    const sortedColKeys = Array.from(cols.keys()).sort((a, b) => a - b);
    for (const c of sortedColKeys) {
      cols.get(c).sort((a, b) => {
        if (a.id === rootId) return -1;
        if (b.id === rootId) return 1;
        const ka = kindRank[a.kind] ?? 9;
        const kb = kindRank[b.kind] ?? 9;
        if (ka !== kb) return ka - kb;
        return String(a.label || a.id).localeCompare(String(b.label || b.id));
      });
    }

    // Compute per-node box dimensions and per-column widths
    const nodeH = 48;
    const rowGap = 16;
    const colGap = 96;
    const colWidths = new Map();
    const nodeWidths = new Map();

    for (const c of sortedColKeys) {
      let maxW = 180;
      for (const n of cols.get(c)) {
        const titleLen = Math.min(34, (n.label || n.id).length);
        const subText = n.type_path || shortFile(n.file, n.line);
        const subLen = Math.min(36, subText.length);
        const estW = Math.max(180, Math.min(286, Math.max(titleLen * 7.2 + 64, subLen * 6.2 + 24)));
        nodeWidths.set(n.id, Math.round(estW));
        if (estW > maxW) maxW = Math.round(estW);
      }
      colWidths.set(c, maxW);
    }

    // Assign X positions for each column
    const colX = new Map();
    let cursorX = 0;
    for (const c of sortedColKeys) {
      colX.set(c, cursorX);
      cursorX += (colWidths.get(c) || 200) + colGap;
    }

    // Initial Y positions centered around 0
    const pos = new Map();
    for (const c of sortedColKeys) {
      const list = cols.get(c);
      const totalH = list.length * nodeH + Math.max(0, list.length - 1) * rowGap;
      const startY = -totalH / 2;
      const cx = colX.get(c) || 0;
      const cw = colWidths.get(c) || 200;
      list.forEach((n, idx) => {
        const nw = nodeWidths.get(n.id) || cw;
        pos.set(n.id, {
          x: cx + Math.round((cw - nw) / 2),
          y: startY + idx * (nodeH + rowGap),
          w: nw,
          h: nodeH,
          col: c
        });
      });
    }

    // One barycenter ordering pass outward from column 0 to reduce crossings
    const orderByNeighborY = (c, neighborMap) => {
      const list = cols.get(c);
      if (!list || list.length <= 1) return;
      const scores = new Map();
      for (const n of list) {
        const nbrs = (neighborMap.get(n.id) || []).filter((id) => pos.has(id));
        if (nbrs.length === 0) {
          scores.set(n.id, pos.get(n.id).y);
        } else {
          let sum = 0;
          for (const nid of nbrs) sum += pos.get(nid).y;
          scores.set(n.id, sum / nbrs.length);
        }
      }
      list.sort((a, b) => (scores.get(a.id) ?? 0) - (scores.get(b.id) ?? 0));
      const totalH = list.length * nodeH + Math.max(0, list.length - 1) * rowGap;
      const startY = -totalH / 2;
      const cx = colX.get(c) || 0;
      const cw = colWidths.get(c) || 200;
      list.forEach((n, idx) => {
        const nw = nodeWidths.get(n.id) || cw;
        pos.set(n.id, {
          x: cx + Math.round((cw - nw) / 2),
          y: startY + idx * (nodeH + rowGap),
          w: nw,
          h: nodeH,
          col: c
        });
      });
    };

    for (const c of sortedColKeys.filter((k) => k > 0)) {
      orderByNeighborY(c, incomingAdj);
    }
    for (const c of sortedColKeys.filter((k) => k < 0).reverse()) {
      orderByNeighborY(c, outgoingAdj);
    }

    return {
      nodes: Array.from(visibleIds).map((id) => nodeById.get(id)),
      edges: activeEdges,
      pos,
      sortedColKeys,
      cols,
      colX,
      colWidths
    };
  }

  function colLabel(c) {
    if (c === 0) return "ROOT";
    if (c < 0) return c === -1 ? "CALLERS / INCOMING" : "INCOMING (" + Math.abs(c) + ")";
    return c === 1 ? "CALLEES / SIGNALS / COMPS" : "OUTGOING (" + c + ")";
  }

  function renderGraph(shouldFit) {
    headersLayer.innerHTML = "";
    edgesLayer.innerHTML = "";
    nodesLayer.innerHTML = "";

    if (!currentGraph || !Array.isArray(currentGraph.nodes) || currentGraph.nodes.length === 0) {
      rootText.textContent = "No graph";
      rootLabel.title = "";
      truncBadge.classList.remove("show");
      statsText.textContent = "0 nodes \xB7 0 edges";
      overlayState.textContent = "No callers, callees, signals, or components found.";
      overlayState.classList.add("show");
      return;
    }

    overlayState.classList.remove("show");
    rootText.textContent = currentGraph.root_label || currentGraph.root;
    rootLabel.title = currentGraph.root;
    truncBadge.classList.toggle("show", Boolean(currentGraph.truncated));

    const layout = computeLayeredLayout(currentGraph);
    statsText.textContent = layout.nodes.length + " nodes \xB7 " + layout.edges.length + " edges";

    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity;
    for (const box of layout.pos.values()) {
      if (box.x < minX) minX = box.x;
      if (box.x + box.w > maxX) maxX = box.x + box.w;
      if (box.y < minY) minY = box.y;
      if (box.y + box.h > maxY) maxY = box.y + box.h;
    }
    if (!Number.isFinite(minX)) {
      minX = 0; maxX = 240; minY = 0; maxY = 120;
    }

    // Column headers above topmost node in each column
    for (const c of layout.sortedColKeys) {
      const list = layout.cols.get(c) || [];
      if (list.length === 0) continue;
      let colTop = Infinity;
      for (const n of list) {
        const b = layout.pos.get(n.id);
        if (b && b.y < colTop) colTop = b.y;
      }
      const headerY = colTop - 16;
      if (headerY - 14 < minY) minY = headerY - 14;
      const cx = (layout.colX.get(c) || 0) + (layout.colWidths.get(c) || 200) / 2;
      const lbl = svgEl("text", {
        x: cx,
        y: headerY,
        "text-anchor": "middle",
        class: "col-header"
      });
      lbl.textContent = colLabel(c);
      headersLayer.appendChild(lbl);
    }

    layoutBounds = { minX, maxX, minY, maxY };

    // Render edges
    const edgeEls = [];
    const showEdgeLabels = layout.edges.length <= 28;
    for (const e of layout.edges) {
      const a = layout.pos.get(e.from);
      const b = layout.pos.get(e.to);
      if (!a || !b) continue;

      const st = EDGE_STYLE[e.kind] || EDGE_STYLE.call;
      let d;
      let midX;
      let midY;

      if (e.from === e.to) {
        // Self-loop above the node
        const x1 = a.x + a.w * 0.35;
        const x2 = a.x + a.w * 0.65;
        const y0 = a.y;
        d = "M " + x1 + " " + y0 + " C " + (x1 - 14) + " " + (y0 - 34) + ", " + (x2 + 14) + " " + (y0 - 34) + ", " + x2 + " " + y0;
        midX = a.x + a.w / 2;
        midY = y0 - 26;
      } else if (a.col === b.col) {
        // Same-column arc on the right side
        const x1 = a.x + a.w;
        const y1 = a.y + a.h / 2;
        const x2 = b.x + b.w;
        const y2 = b.y + b.h / 2;
        const bulge = Math.max(42, Math.abs(y2 - y1) * 0.32);
        d = "M " + x1 + " " + y1 + " C " + (x1 + bulge) + " " + y1 + ", " + (x2 + bulge) + " " + y2 + ", " + x2 + " " + y2;
        midX = Math.max(x1, x2) + bulge * 0.72;
        midY = (y1 + y2) / 2;
      } else {
        const leftToRight = a.x < b.x;
        const x1 = leftToRight ? a.x + a.w : a.x;
        const y1 = a.y + a.h / 2;
        const x2 = leftToRight ? b.x : b.x + b.w;
        const y2 = b.y + b.h / 2;
        const dx = Math.max(36, Math.abs(x2 - x1) * 0.48);
        const cx1 = leftToRight ? x1 + dx : x1 - dx;
        const cx2 = leftToRight ? x2 - dx : x2 + dx;
        d = "M " + x1 + " " + y1 + " C " + cx1 + " " + y1 + ", " + cx2 + " " + y2 + ", " + x2 + " " + y2;
        midX = (x1 + x2) / 2;
        midY = (y1 + y2) / 2;
      }

      const pathAttrs = {
        d,
        class: "edge-path",
        stroke: st.color,
        "marker-end": "url(#arrow-" + (EDGE_STYLE[e.kind] ? e.kind : "call") + ")"
      };
      if (st.dash) {
        pathAttrs["stroke-dasharray"] = st.dash;
      }
      const p = svgEl("path", pathAttrs);
      edgesLayer.appendChild(p);

      let labelGroup = null;
      if (e.label && showEdgeLabels) {
        const txt = truncateStr(e.label, 22);
        const lw = txt.length * 5.8 + 10;
        labelGroup = svgEl("g", {});
        labelGroup.appendChild(svgEl("rect", {
          x: midX - lw / 2,
          y: midY - 8,
          width: lw,
          height: 15,
          class: "edge-label-bg"
        }));
        const t = svgEl("text", {
          x: midX,
          y: midY + 3,
          "text-anchor": "middle",
          class: "edge-label-text"
        });
        t.textContent = txt;
        labelGroup.appendChild(t);
        edgesLayer.appendChild(labelGroup);
      }

      edgeEls.push({ edge: e, path: p, labelGroup });
    }

    // Render nodes
    const qLower = searchQuery.trim().toLowerCase();
    const nodeEls = new Map();

    for (const n of layout.nodes) {
      const box = layout.pos.get(n.id);
      if (!box) continue;
      const ks = NODE_KIND_STYLE[n.kind] || NODE_KIND_STYLE.proc;
      const isRoot = n.id === currentGraph.root || n.direction === "root";
      const hasLoc = Boolean(n.file);
      const isMatch = Boolean(
        qLower &&
        (String(n.label || "").toLowerCase().includes(qLower) ||
          String(n.type_path || "").toLowerCase().includes(qLower) ||
          String(n.file || "").toLowerCase().includes(qLower))
      );

      const classes = ["node-g"];
      if (isRoot) classes.push("is-root");
      if (!hasLoc) classes.push("no-loc");
      if (isMatch) classes.push("is-match");

      const g = svgEl("g", {
        class: classes.join(" "),
        transform: "translate(" + box.x + "," + box.y + ")"
      });

      // Main card
      g.appendChild(svgEl("rect", { x: 0, y: 0, width: box.w, height: box.h, class: "node-rect" }));

      // Left kind accent bar
      g.appendChild(svgEl("rect", {
        x: 0, y: 0, width: 4, height: box.h, rx: 2, ry: 2,
        fill: ks.color
      }));

      // Kind mini-badge
      const badgeW = ks.tag.length * 6.2 + 8;
      g.appendChild(svgEl("rect", {
        x: box.w - badgeW - 7, y: 7, width: badgeW, height: 15, rx: 3, ry: 3,
        fill: ks.color, opacity: "0.88"
      }));
      const badgeText = svgEl("text", {
        x: box.w - badgeW / 2 - 7, y: 17.5, "text-anchor": "middle",
        class: "node-badge-text"
      });
      badgeText.textContent = ks.tag;
      g.appendChild(badgeText);

      // Node title
      const maxTitleChars = Math.max(10, Math.floor((box.w - badgeW - 22) / 7));
      const titleEl = svgEl("text", { x: 11, y: 19, class: "node-title" });
      titleEl.textContent = truncateStr(n.label || n.id, maxTitleChars);
      g.appendChild(titleEl);

      // Node subtitle (type_path or file:line)
      const subRaw = n.file ? shortFile(n.file, n.line) : (n.type_path || n.kind);
      const maxSubChars = Math.max(14, Math.floor((box.w - 20) / 6.2));
      const subEl = svgEl("text", { x: 11, y: 37, class: "node-sub" });
      subEl.textContent = truncateStr(subRaw, maxSubChars);
      g.appendChild(subEl);

      // Hover highlight + tooltip
      g.addEventListener("mouseenter", (ev) => {
        highlightNode(n.id, nodeEls, edgeEls);
        showTooltip(n, ev);
      });
      g.addEventListener("mousemove", (ev) => {
        moveTooltip(ev);
      });
      g.addEventListener("mouseleave", () => {
        clearHighlight(nodeEls, edgeEls);
        hideTooltip();
      });
      g.addEventListener("click", (ev) => {
        ev.stopPropagation();
        if (dragState && dragState.moved) return;
        if (n.file) {
          vscode.postMessage({
            type: "jump",
            file: n.file,
            line: n.line || 1,
            column: n.column
          });
        }
      });

      nodesLayer.appendChild(g);
      nodeEls.set(n.id, g);
    }

    if (shouldFit) {
      fitToView();
    } else {
      applyTransform();
    }
  }

  function highlightNode(nodeId, nodeEls, edgeEls) {
    const connected = new Set([nodeId]);
    for (const item of edgeEls) {
      const hit = item.edge.from === nodeId || item.edge.to === nodeId;
      item.path.classList.toggle("hi", hit);
      item.path.classList.toggle("dim", !hit);
      if (hit) {
        connected.add(item.edge.from);
        connected.add(item.edge.to);
      }
    }
    for (const [id, el] of nodeEls.entries()) {
      el.classList.toggle("dim", !connected.has(id));
    }
  }

  function clearHighlight(nodeEls, edgeEls) {
    for (const item of edgeEls) {
      item.path.classList.remove("hi", "dim");
    }
    for (const el of nodeEls.values()) {
      el.classList.remove("dim");
    }
  }

  function showTooltip(node, ev) {
    tooltip.innerHTML = "";
    const tEl = document.createElement("div");
    tEl.className = "tt-title";
    tEl.textContent = node.label || node.id;
    tooltip.appendChild(tEl);

    if (node.type_path) {
      const m1 = document.createElement("div");
      m1.className = "tt-meta";
      m1.textContent = "Type: " + node.type_path + (node.proc_name ? " / " + node.proc_name : "");
      tooltip.appendChild(m1);
    }
    if (node.file) {
      const m2 = document.createElement("div");
      m2.className = "tt-meta";
      m2.textContent = node.file + (node.line ? ":" + node.line : "");
      tooltip.appendChild(m2);

      const hint = document.createElement("div");
      hint.className = "tt-hint";
      hint.textContent = "Click to open in editor";
      tooltip.appendChild(hint);
    }
    tooltip.classList.add("show");
    moveTooltip(ev);
  }

  function moveTooltip(ev) {
    const rect = stage.getBoundingClientRect();
    let x = ev.clientX - rect.left + 14;
    let y = ev.clientY - rect.top + 14;
    const tw = tooltip.offsetWidth || 220;
    const th = tooltip.offsetHeight || 60;
    if (x + tw > rect.width - 8) x = Math.max(8, ev.clientX - rect.left - tw - 12);
    if (y + th > rect.height - 8) y = Math.max(8, ev.clientY - rect.top - th - 12);
    tooltip.style.left = x + "px";
    tooltip.style.top = y + "px";
  }

  function hideTooltip() {
    tooltip.classList.remove("show");
  }

  // Pan & zoom interactions
  svg.addEventListener("wheel", (ev) => {
    ev.preventDefault();
    const rect = svg.getBoundingClientRect();
    const mx = ev.clientX - rect.left;
    const my = ev.clientY - rect.top;
    const factor = ev.deltaY < 0 ? 1.16 : 1 / 1.16;
    const nextScale = Math.max(0.2, Math.min(2.6, cam.scale * factor));
    const ratio = nextScale / cam.scale;
    cam.tx = mx - (mx - cam.tx) * ratio;
    cam.ty = my - (my - cam.ty) * ratio;
    cam.scale = nextScale;
    applyTransform();
  }, { passive: false });

  svg.addEventListener("mousedown", (ev) => {
    if (ev.button !== 0 && ev.button !== 1) return;
    dragState = {
      startX: ev.clientX,
      startY: ev.clientY,
      origTx: cam.tx,
      origTy: cam.ty,
      moved: false
    };
  });

  window.addEventListener("mousemove", (ev) => {
    if (!dragState) return;
    const dx = ev.clientX - dragState.startX;
    const dy = ev.clientY - dragState.startY;
    if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
      dragState.moved = true;
      svg.classList.add("dragging");
    }
    if (dragState.moved) {
      cam.tx = dragState.origTx + dx;
      cam.ty = dragState.origTy + dy;
      applyTransform();
    }
  });

  window.addEventListener("mouseup", () => {
    if (!dragState) return;
    const wasMoved = dragState.moved;
    svg.classList.remove("dragging");
    // Delay clearing dragState by one tick so node click handler can see dragState.moved
    setTimeout(() => {
      if (dragState && dragState.moved === wasMoved) {
        dragState = null;
      }
    }, 0);
  });

  // Toolbar controls
  for (const btn of depthBtns) {
    btn.onclick = () => {
      const d = Number(btn.dataset.depth) || 1;
      currentDepth = d;
      depthBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.depth) === d));
      vscode.postMessage({ type: "setDepth", depth: d });
    };
  }

  for (const chip of filterChips) {
    chip.onclick = () => {
      const kind = chip.dataset.edge;
      if (!kind) return;
      if (enabledEdges.has(kind)) {
        enabledEdges.delete(kind);
        chip.classList.remove("active");
      } else {
        enabledEdges.add(kind);
        chip.classList.add("active");
      }
      renderGraph(false);
    };
  }

  filterInput.addEventListener("input", () => {
    searchQuery = filterInput.value;
    renderGraph(false);
  });

  document.getElementById("btnFit").onclick = () => fitToView();
  document.getElementById("btnRefresh").onclick = () => {
    vscode.postMessage({ type: "refresh" });
  };

  window.addEventListener("message", (event) => {
    const msg = event.data;
    if (!msg) return;
    if (msg.type === "loading") {
      if (typeof msg.depth === "number") {
        currentDepth = msg.depth;
        depthBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.depth) === currentDepth));
      }
      overlayState.textContent = "Loading call & signal graph (depth " + currentDepth + ")...";
      overlayState.classList.add("show");
    } else if (msg.type === "graph") {
      currentGraph = msg.graph || null;
      if (typeof msg.depth === "number") {
        currentDepth = msg.depth;
        depthBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.depth) === currentDepth));
      }
      renderGraph(true);
    } else if (msg.type === "error") {
      overlayState.textContent = "Error: " + (msg.message || "Failed to load call graph");
      overlayState.classList.add("show");
    }
  });

  vscode.postMessage({ type: "ready" });
})();
</script>
</body>
</html>`}var vscode5=__toESM(require("vscode")),import_child_process3=require("child_process"),path4=__toESM(require("path")),FILE_LINE_COLON_RE=/([A-Za-z0-9_./\\-]+\.dm(?:e)?):(\d+)/,FILE_LINE_COMMA_RE=/([A-Za-z0-9_./\\-]+\.dm(?:e)?),\s*(?:line\s+)?(\d+)/i,DURATION_RE=/(?:\(|\[|\bin\s+)(\d+(?:\.\d+)?)\s*(ms|s)\b/i,UNIT_TEST_PATH_RE=/(\/datum\/unit_test\/[A-Za-z0-9_/]+)/,PASS_LINE_RE=/^\s*(?:\[\s*PASS(?:ED)?\s*\]|PASS(?:ED)?\b|✓|✔|SUCCEEDED\b)[:\-\s]*(.*)$/i,FAIL_LINE_RE=/^\s*(?:\[\s*FAIL(?:ED|URE)?\s*\]|FAIL(?:ED|URE)?\b|✗|✘)[:\-\s]*(.*)$/i,SKIP_LINE_RE=/^\s*(?:\[\s*SKIP(?:PED)?\s*\]|SKIP(?:PED)?\b)[:\-\s]*(.*)$/i,INLINE_PASS_RE=/\bPASS(?:ED)?\s*:\s*(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i,INLINE_FAIL_RE=/\bFAIL(?:ED|URE)?\s*:\s*(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i,INLINE_SKIP_RE=/\bSKIP(?:PED)?\s*:\s*(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i,START_TEST_RE=/(?:Running|Starting|Executing)\s+(?:unit\s+test\s+)?(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i,ASSERT_RE=/\b(TEST_ASSERT\w*|TEST_FAIL|FAIL_TEST|Assertion failed)\b/i,RUNTIME_RE=/\b(runtime error|Runtime in\b|RUNTIME:)/i;function extractLocation(line){let colonMatch=FILE_LINE_COLON_RE.exec(line);if(colonMatch){let ln=Number.parseInt(colonMatch[2],10);if(Number.isFinite(ln)&&ln>0)return{file:colonMatch[1],line:ln}}let commaMatch=FILE_LINE_COMMA_RE.exec(line);if(commaMatch){let ln=Number.parseInt(commaMatch[2],10);if(Number.isFinite(ln)&&ln>0)return{file:commaMatch[1],line:ln}}}function extractDurationMs(line){let m=DURATION_RE.exec(line);if(!m)return;let value=Number.parseFloat(m[1]);if(!(!Number.isFinite(value)||value<0))return m[2].toLowerCase()==="s"?Math.round(value*1e3):Math.round(value)}function shortTestName(raw){let trimmed=raw.trim().replace(/\/(?:Run|Destroy|New)$/i,""),parts=trimmed.split("/").filter(Boolean);return parts.length>0?parts[parts.length-1]:trimmed}function parseDmTestOutput(output,testNames){let results={},aliasToCanonical=new Map,lowerAliasToCanonical=new Map,registerTest=canonical=>{results[canonical]||(results[canonical]={name:canonical,status:"unknown",messages:[]});let short=shortTestName(canonical),fullPath=canonical.startsWith("/")?canonical:`/datum/unit_test/${short}`;for(let alias of[canonical,short,fullPath]){if(!alias)continue;aliasToCanonical.has(alias)||aliasToCanonical.set(alias,canonical);let lower=alias.toLowerCase();lowerAliasToCanonical.has(lower)||lowerAliasToCanonical.set(lower,canonical)}};for(let name of testNames)registerTest(name);let resolveMentionedTest=text=>{let pathMatch=UNIT_TEST_PATH_RE.exec(text);if(pathMatch){let cleaned=pathMatch[1].replace(/\/(?:Run|Destroy|New)$/i,""),direct=aliasToCanonical.get(cleaned)??aliasToCanonical.get(shortTestName(cleaned))??lowerAliasToCanonical.get(cleaned.toLowerCase())??lowerAliasToCanonical.get(shortTestName(cleaned).toLowerCase());if(direct)return direct;if(testNames.length===0){let dynamicKey=shortTestName(cleaned);return registerTest(dynamicKey),dynamicKey}}let tokens=text.split(/[\s:,()[\]{}'"]+/).filter(Boolean);for(let tok of tokens){let hit=aliasToCanonical.get(tok)??lowerAliasToCanonical.get(tok.toLowerCase());if(hit)return hit}return null},singleFallback=testNames.length===1?testNames[0]:null,globalErrors=[],activeTest=singleFallback,lastFailedTest=null,pendingFailures=[],ensureOutcome=canonical=>(results[canonical]||registerTest(canonical),results[canonical]),flushPendingInto=outcome=>{for(let pending of pendingFailures)pending.location&&!outcome.location&&(outcome.location=pending.location),outcome.messages.push(pending.line);pendingFailures=[]},lines=output.split(/\r?\n/);for(let rawLine of lines){let line=rawLine.trim();if(!line)continue;let loc=extractLocation(line),dur=extractDurationMs(line),startMatch=START_TEST_RE.exec(line);if(startMatch){let target=resolveMentionedTest(startMatch[1]);target&&(activeTest=target,lastFailedTest=null)}let passMatch=PASS_LINE_RE.exec(line)??INLINE_PASS_RE.exec(line);if(passMatch){let target=resolveMentionedTest(passMatch[1]??line)??activeTest;if(target){let outcome=ensureOutcome(target);outcome.status!=="failed"&&(outcome.status="passed"),dur!==void 0&&(outcome.durationMs=dur),activeTest=singleFallback,lastFailedTest=null,pendingFailures=[];continue}}let failMatch=FAIL_LINE_RE.exec(line)??INLINE_FAIL_RE.exec(line);if(failMatch){let target=resolveMentionedTest(failMatch[1]??line)??activeTest??singleFallback;if(target){let outcome=ensureOutcome(target);outcome.status="failed",dur!==void 0&&(outcome.durationMs=dur),flushPendingInto(outcome),loc&&!outcome.location&&(outcome.location=loc),outcome.messages.push(line),activeTest=singleFallback,lastFailedTest=target}else globalErrors.push(line);continue}let skipMatch=SKIP_LINE_RE.exec(line)??INLINE_SKIP_RE.exec(line);if(skipMatch){let target=resolveMentionedTest(skipMatch[1]??line)??activeTest;if(target){let outcome=ensureOutcome(target);outcome.status==="unknown"&&(outcome.status="skipped"),dur!==void 0&&(outcome.durationMs=dur),activeTest=singleFallback,lastFailedTest=null,pendingFailures=[];continue}}if(ASSERT_RE.test(line)){let target=resolveMentionedTest(line)??activeTest;if(target){let outcome=ensureOutcome(target);outcome.status="failed",loc&&!outcome.location&&(outcome.location=loc),outcome.messages.push(line),lastFailedTest=target}else pendingFailures.push({line,location:loc});continue}if(RUNTIME_RE.test(line)){let target=resolveMentionedTest(line)??activeTest;if(target){let outcome=ensureOutcome(target);outcome.status="failed",loc&&!outcome.location&&(outcome.location=loc),outcome.messages.push(line),lastFailedTest=target}else pendingFailures.push({line,location:loc});globalErrors.push(line);continue}let mentioned=resolveMentionedTest(line);mentioned&&(activeTest=mentioned);let detailTarget=(activeTest&&results[activeTest]?.status==="failed"?activeTest:null)??lastFailedTest;if(detailTarget&&results[detailTarget]?.status==="failed"){let outcome=results[detailTarget];loc&&!outcome.location&&(outcome.location=loc),(loc||/^\s*(?:at\b|source file:|proc name:|Expected\b|Actual\b|Got\b)/i.test(line))&&outcome.messages.push(line)}}for(let leftover of pendingFailures)globalErrors.includes(leftover.line)||globalErrors.push(leftover.line);let passedCount=0,failedCount=0,skippedCount=0;for(let outcome of Object.values(results))outcome.status==="passed"?passedCount+=1:outcome.status==="failed"?failedCount+=1:outcome.status==="skipped"&&(skippedCount+=1);return{results,globalErrors,passedCount,failedCount,skippedCount}}function deriveGroupName(test){if(test.group&&test.group.trim())return test.group.trim();let normalized=(test.file||test.abs_path||"").replace(/\\/g,"/"),marker="/unit_tests/",idx=normalized.toLowerCase().indexOf(marker);if(idx>=0){let rest=normalized.slice(idx+marker.length),slashIdx=rest.lastIndexOf("/");return slashIdx>0?rest.slice(0,slashIdx):rest||"unit_tests"}return path4.basename(normalized)||"unit_tests"}function dedupeDefinesWithUnitTests(defines){let out=[],seen=new Set,add=spec=>{let trimmed=spec.trim();if(!trimmed)return;let key=trimmed.split("=")[0].trim();!key||seen.has(key)||(seen.add(key),out.push(trimmed))};add("UNIT_TESTS");for(let d of defines)add(d);return out}function toTerminalOutput(text){return text.replace(/\r?\n/g,`\r
`)}var DmUnitTestController=class{deps;controller=null;profiles=[];testInfoById=new Map;testItemById=new Map;constructor(deps){if(this.deps=deps,typeof vscode5.tests?.createTestController!="function"){this.deps.log("[tests] VS Code Testing API unavailable; DMRun Test Explorer disabled.");return}let controller=vscode5.tests.createTestController("dmrun.unitTests","DMRun Unit Tests");this.controller=controller,controller.refreshHandler=async()=>{await this.refresh()},controller.resolveHandler=async item=>{item||await this.refresh()};let runProfile=controller.createRunProfile("Run DM Unit Tests",vscode5.TestRunProfileKind.Run,async(request,token)=>{await this.handleRun(request,token)},!0),debugProfile=controller.createRunProfile("Debug DM Unit Test",vscode5.TestRunProfileKind.Debug,async(request,token)=>{await this.handleDebug(request,token)},!1);this.profiles.push(runProfile,debugProfile)}async refresh(){if(this.controller)try{let response=await this.deps.discoverUnitTests();if(this.testInfoById.clear(),this.testItemById.clear(),!response||!Array.isArray(response.tests)||response.tests.length===0){this.controller.items.replace([]),response?.requires_unit_tests_define&&this.deps.log("[tests] 0 unit tests indexed (project guards tests behind #ifdef UNIT_TESTS; add UNIT_TESTS to dmrun.defines to index all tests).");return}let grouped=new Map;for(let t2 of response.tests){let grp=deriveGroupName(t2),bucket=grouped.get(grp);bucket||(bucket=[],grouped.set(grp,bucket)),bucket.push(t2)}let rootItems=[],sortedGroups=Array.from(grouped.entries()).sort(([a],[b])=>a.localeCompare(b));for(let[groupName,tests2]of sortedGroups){let groupId=`group:${groupName}`,groupItem=this.controller.createTestItem(groupId,groupName);groupItem.canResolveChildren=!1,groupItem.description=`${tests2.length}`;let sortedTests=[...tests2].sort((a,b)=>a.name.localeCompare(b.name));for(let info of sortedTests){let itemId=info.id||info.type_path||`${groupName}:${info.name}`,uri=info.abs_path?vscode5.Uri.file(info.abs_path):void 0,item=this.controller.createTestItem(itemId,info.name,uri),line1=info.line>0?info.line:info.run_line??1,line0=Math.max(0,line1-1);item.range=new vscode5.Range(line0,0,line0,80),item.description=info.file?`${path4.basename(info.file)}:${line1}`:info.type_path,item.canResolveChildren=!1,groupItem.children.add(item),this.testInfoById.set(itemId,info),this.testItemById.set(itemId,item)}rootItems.push(groupItem)}this.controller.items.replace(rootItems),this.deps.log(`[tests] discovered ${response.tests.length} DM unit test(s) across ${rootItems.length} group(s).`)}catch(err){let msg=err instanceof Error?err.message:String(err);this.deps.log(`[tests] discovery failed: ${msg}`)}}dispose(){for(let profile of this.profiles)profile.dispose();this.profiles.length=0,this.controller?.dispose(),this.testInfoById.clear(),this.testItemById.clear()}collectTargetTests(request){if(!this.controller)return[];let excluded=new Set((request.exclude??[]).map(item=>item.id)),seen=new Set,targets=[],visit=item=>{if(excluded.has(item.id))return;let info=this.testInfoById.get(item.id);if(info){seen.has(item.id)||(seen.add(item.id),targets.push({item,info}));return}item.children.forEach(child=>visit(child))};if(request.include&&request.include.length>0)for(let item of request.include)visit(item);else this.controller.items.forEach(item=>visit(item));return targets}async handleRun(request,token){if(!this.controller)return;this.testInfoById.size===0&&await this.refresh();let targets=this.collectTargetTests(request),run=this.controller.createTestRun(request,"DMRun Unit Tests");if(targets.length===0){run.appendOutput(`DMRun: No unit tests selected or discovered.\r
`),run.end();return}for(let{item}of targets)run.enqueued(item);let cfg=await this.deps.resolveRunConfig();if(!cfg){let msg=new vscode5.TestMessage("DMRun: Could not resolve `dmrun` binary or active `.dme` project. Check `dmrun.binPath` and active `.dme`.");run.appendOutput(`${String(msg.message)}\r
`);for(let{item}of targets)run.errored(item,msg);run.end();return}let effectiveDefines=dedupeDefinesWithUnitTests(cfg.defines),args=["run",cfg.dmePath,"--headless","--ticks","40"];for(let def of effectiveDefines)args.push("-D",def);let childEnv={...process.env},isSingleSubset=targets.length===1;isSingleSubset&&(childEnv.TEST_ONLY=targets[0].info.name);let cmdLine=`${cfg.dmrunBin} ${args.join(" ")}`;this.deps.log(`[tests] running ${targets.length} test(s): ${cmdLine}${isSingleSubset?` (TEST_ONLY=${targets[0].info.name})`:""}`),run.appendOutput(toTerminalOutput(`> ${cmdLine}${isSingleSubset?` [TEST_ONLY=${targets[0].info.name}]`:""}
`));let startedAt=Date.now();for(let{item}of targets)run.started(item);let chunks=[],cancelled=token.isCancellationRequested,exitResult=await new Promise(resolve2=>{if(cancelled){resolve2({code:null});return}let spawnOpts={cwd:cfg.cwd,stdio:["pipe","pipe","pipe"],windowsHide:!0,env:childEnv},child=(0,import_child_process3.spawn)(cfg.dmrunBin,args,spawnOpts),cancelSub=token.onCancellationRequested(()=>{cancelled=!0,run.appendOutput(`\r
[DMRun] Test run cancelled by user.\r
`);try{child.kill("SIGTERM")}catch{}}),handleChunk=buf=>{let text=buf.toString("utf8");chunks.push(text),run.appendOutput(toTerminalOutput(text))};child.stdout.on("data",handleChunk),child.stderr.on("data",handleChunk);let settled=!1,finish=res=>{settled||(settled=!0,cancelSub.dispose(),resolve2(res))};child.once("error",err=>{run.appendOutput(toTerminalOutput(`
[DMRun] Failed to spawn dmrun: ${err.message}
`)),finish({code:null,error:err})}),child.on("close",code=>{finish({code})})}),elapsedMs=Math.max(0,Date.now()-startedAt);if(cancelled){for(let{item}of targets)run.skipped(item);run.end();return}if(exitResult.error){let errMsg=new vscode5.TestMessage(`Failed to execute dmrun: ${exitResult.error.message}`);for(let{item}of targets)run.errored(item,errMsg,elapsedMs);run.end();return}let fullOutput=chunks.join(""),testNames=targets.map(t2=>t2.info.name),parsed=parseDmTestOutput(fullOutput,testNames),buildLocation=loc=>{if(!loc)return;let absFile=path4.isAbsolute(loc.file)?loc.file:path4.resolve(cfg.cwd,loc.file),ln0=Math.max(0,loc.line-1);return new vscode5.Location(vscode5.Uri.file(absFile),new vscode5.Range(ln0,0,ln0,120))},anyExplicitResult=parsed.passedCount>0||parsed.failedCount>0||parsed.skippedCount>0;for(let{item,info}of targets){let outcome=parsed.results[info.name],dur=outcome?.durationMs??elapsedMs;if(outcome?.status==="passed")run.passed(item,dur);else if(outcome?.status==="failed"){let text=outcome.messages.length>0?outcome.messages.join(`
`):`Unit test ${info.type_path} failed (exit code ${exitResult.code??"unknown"}).`,msg=new vscode5.TestMessage(text),loc=buildLocation(outcome.location);loc&&(msg.location=loc),run.failed(item,msg,dur)}else if(outcome?.status==="skipped")run.skipped(item);else if(exitResult.code!==0||parsed.globalErrors.length>0){let detail=parsed.globalErrors.length>0?parsed.globalErrors.slice(0,8).join(`
`):`dmrun exited with code ${exitResult.code??"unknown"} without reporting a result for ${info.name}.`,msg=new vscode5.TestMessage(detail),fallbackLoc=parsed.globalErrors.length>0?extractLocation(parsed.globalErrors[0]):void 0,loc=buildLocation(fallbackLoc);loc&&(msg.location=loc),run.failed(item,msg,elapsedMs)}else anyExplicitResult?run.skipped(item):run.passed(item,elapsedMs)}run.end()}async handleDebug(request,token){if(!this.controller)return;this.testInfoById.size===0&&await this.refresh();let targets=this.collectTargetTests(request),run=this.controller.createTestRun(request,"Debug DM Unit Test");if(targets.length===0){run.appendOutput(`DMRun: No unit test selected to debug.\r
`),run.end();return}if(!this.deps.startDebugTest){let msg=new vscode5.TestMessage("DMRun: Debugging unit tests is not configured in this host.");run.appendOutput(`${String(msg.message)}\r
`);for(let{item}of targets)run.errored(item,msg);run.end();return}for(let{item,info}of targets){if(token.isCancellationRequested){run.skipped(item);continue}run.started(item),run.appendOutput(toTerminalOutput(`[DMRun] Launching DAP debugger for ${info.type_path} (${info.file}:${info.line})...
`));try{await this.deps.startDebugTest(info)}catch(err){let errText=err instanceof Error?err.message:String(err);run.errored(item,new vscode5.TestMessage(`Failed to start debug session: ${errText}`))}break}run.end()}};var vscode6=__toESM(require("vscode")),fs2=__toESM(require("fs")),path5=__toESM(require("path"));var DmObjectTreeProvider=class{_onDidChangeTreeData=new vscode6.EventEmitter;onDidChangeTreeData=this._onDidChangeTreeData.event;includeBuiltins=!1;includeInherited=!1;filterQuery="";getClient;constructor(getClient){this.getClient=getClient}get builtinsShown(){return this.includeBuiltins}get inheritedShown(){return this.includeInherited}get currentFilter(){return this.filterQuery}refresh(){this._onDidChangeTreeData.fire()}toggleBuiltins(){return this.includeBuiltins=!this.includeBuiltins,this.refresh(),this.includeBuiltins}toggleInherited(){return this.includeInherited=!this.includeInherited,this.refresh(),this.includeInherited}setFilter(query){this.filterQuery=query.trim(),this.refresh()}getParent(element){return element.parent}getTreeItem(element){let dto=element.dto,collapsible=dto.hasChildren?vscode6.TreeItemCollapsibleState.Collapsed:vscode6.TreeItemCollapsibleState.None,label=dto.kind==="group"&&dto.path==="__globals_procs__"?t("tree.globalProcs"):dto.kind==="group"&&dto.path==="__globals_vars__"?t("tree.globalVars"):dto.kind==="group"&&dto.path==="__macros__"?t("tree.macros"):dto.kind==="type"&&this.filterQuery&&dto.path?dto.path:dto.label,item=new vscode6.TreeItem(label,collapsible);switch(item.id=dto.id,item.description=dto.detail??"",item.contextValue=dto.iconInfo?`${dto.kind}:hasIcon`:dto.kind,dto.kind){case"group":item.iconPath=new vscode6.ThemeIcon("folder-library");break;case"type":item.iconPath=new vscode6.ThemeIcon(dto.isBuiltin?"symbol-interface":"symbol-class");break;case"proc":item.iconPath=new vscode6.ThemeIcon(dto.isOverride?"symbol-method":"symbol-function");break;case"verb":item.iconPath=new vscode6.ThemeIcon("symbol-event");break;case"var":item.iconPath=new vscode6.ThemeIcon(dto.isInherited?"symbol-property":"symbol-field");break;case"macro":item.iconPath=new vscode6.ThemeIcon("symbol-constant");break}let tooltipLines=[];return dto.path&&tooltipLines.push(`\`${dto.path}\``),dto.detail&&tooltipLines.push(dto.detail),dto.iconInfo?.path&&tooltipLines.push(`Icon: \`${path5.basename(dto.iconInfo.path)}\`${dto.iconInfo.state?` ("${dto.iconInfo.state}")`:""}`),tooltipLines.length>0&&(item.tooltip=new vscode6.MarkdownString(tooltipLines.join(`

`))),dto.location&&(item.command={command:"dmrun.gotoLocation",title:t("tree.gotoDef"),arguments:[dto.location]}),item}async getChildren(element){let client=this.getClient();if(!client?.isRunning)return[];try{let parentPath=element?.dto.path??"";return(await client.objectTree({path:parentPath,includeBuiltins:this.includeBuiltins,includeInherited:this.includeInherited,filter:element?void 0:this.filterQuery||void 0})).map(dto=>({dto,parent:element}))}catch{return[]}}};function buildAssetFolderTree(entries,rootDir,fileKind,autoExpand=!1){let rootTrie={name:"",relPath:"",folders:new Map,files:[]};for(let entry of entries){let normalized=entry.path.replace(/\\/g,"/").replace(/^\/+/,""),parts=normalized.split("/").filter(Boolean);if(parts.length===0)continue;let cur=rootTrie;for(let i=0;i<parts.length-1;i++){let seg=parts[i],next=cur.folders.get(seg);next||(next={name:seg,relPath:cur.relPath?`${cur.relPath}/${seg}`:seg,folders:new Map,files:[]},cur.folders.set(seg,next)),cur=next}cur.files.push({path:normalized,name:entry.name||parts[parts.length-1],size:entry.size})}let countFiles=node=>{let total=node.files.length;for(let child of node.folders.values())total+=countFiles(child);return total},toNodes=node=>{let folderNodes=[],sortedFolders=[...node.folders.values()].sort((a,b)=>a.name.localeCompare(b.name));for(let sub of sortedFolders){let label=sub.name;for(;sub.files.length===0&&sub.folders.size===1;){let onlyChild=sub.folders.values().next().value;label=`${label}/${onlyChild.name}`,sub=onlyChild}folderNodes.push({kind:"folder",id:`${fileKind}:dir:${sub.relPath}`,label,assetKind:fileKind,relPath:sub.relPath,fullPath:path5.join(rootDir,sub.relPath),fileCount:countFiles(sub),children:toNodes(sub),autoExpand})}let fileNodes=[...node.files].sort((a,b)=>a.name.localeCompare(b.name)).map(e=>({kind:fileKind,id:`${fileKind}:file:${e.path}`,label:e.name,assetKind:fileKind,relPath:e.path,fullPath:path5.isAbsolute(e.path)?e.path:path5.join(rootDir,e.path),size:e.size}));return[...folderNodes,...fileNodes]};return toNodes(rootTrie)}var DmAssetsTreeProvider=class{_onDidChangeTreeData=new vscode6.EventEmitter;onDidChangeTreeData=this._onDidChangeTreeData.event;filterQuery="";bridge;getWorkspaceRoots;constructor(bridge,getWorkspaceRoots2){this.bridge=bridge,this.getWorkspaceRoots=getWorkspaceRoots2}refresh(){this._onDidChangeTreeData.fire()}setFilter(query){this.filterQuery=query.trim(),this.refresh()}get currentFilter(){return this.filterQuery}getTreeItem(element){if(element.kind==="group"){let item2=new vscode6.TreeItem(element.label,this.filterQuery?vscode6.TreeItemCollapsibleState.Expanded:vscode6.TreeItemCollapsibleState.Collapsed);return item2.id=element.id,item2.iconPath=new vscode6.ThemeIcon(element.assetKind==="dmi"?"file-media":"map"),item2}if(element.kind==="folder"){let item2=new vscode6.TreeItem(element.label,element.autoExpand?vscode6.TreeItemCollapsibleState.Expanded:vscode6.TreeItemCollapsibleState.Collapsed);return item2.id=element.id,item2.description=typeof element.fileCount=="number"?String(element.fileCount):"",item2.tooltip=element.relPath??element.label,item2.iconPath=new vscode6.ThemeIcon("folder"),item2.contextValue="folder",item2}let item=new vscode6.TreeItem(element.label,vscode6.TreeItemCollapsibleState.None);return item.id=element.id,item.description=typeof element.size=="number"?`${(element.size/1024).toFixed(1)} KB`:"",item.tooltip=element.relPath??element.fullPath??element.label,item.contextValue=element.kind,element.kind==="dmi"&&element.fullPath?(item.iconPath=new vscode6.ThemeIcon("file-media"),item.command={command:"vscode.openWith",title:t("tree.openDmiEditor"),arguments:[vscode6.Uri.file(element.fullPath),"dmrun.dmiEditor"]}):element.kind==="dmm"&&element.fullPath&&(item.iconPath=new vscode6.ThemeIcon("map"),item.command={command:"dmrun.previewDmm",title:t("tree.previewDmm"),arguments:[vscode6.Uri.file(element.fullPath)]}),item}async getChildren(element){if(!element)return[{kind:"group",id:"group:dmi",assetKind:"dmi",label:t("tree.dmiGroup")},{kind:"group",id:"group:dmm",assetKind:"dmm",label:t("tree.dmmGroup")}];if(element.kind==="folder")return element.children??[];let root=this.getWorkspaceRoots()[0];if(!root)return[];let isDmi=element.assetKind==="dmi"||element.label.includes("DMI"),entries=[];try{entries=isDmi?await this.bridge.listDmiFiles(this.filterQuery||void 0):await this.bridge.listDmmFiles(this.filterQuery||void 0)}catch{entries=[]}return entries.length===0&&(entries=scanWorkspaceByExt(root,isDmi?".dmi":".dmm",this.filterQuery,5e3)),buildAssetFolderTree(entries,root,isDmi?"dmi":"dmm",!!this.filterQuery)}};function scanWorkspaceByExt(root,ext,query,limit){let out=[],q=query.trim().toLowerCase(),skip=new Set([".git","node_modules","target",".dmrun-cache","dist"]),walk=(dir,depth)=>{if(depth>12||out.length>=limit)return;let items;try{items=fs2.readdirSync(dir,{withFileTypes:!0})}catch{return}for(let entry of items){if(out.length>=limit)return;if(entry.isDirectory())skip.has(entry.name)||walk(path5.join(dir,entry.name),depth+1);else if(entry.isFile()&&entry.name.toLowerCase().endsWith(ext)){let full=path5.join(dir,entry.name),rel=path5.relative(root,full).split(path5.sep).join("/");if(q&&!rel.toLowerCase().includes(q))continue;let size=0;try{size=fs2.statSync(full).size}catch{}out.push({path:rel,name:entry.name,size})}}};return walk(root,0),out.sort((a,b)=>a.path.localeCompare(b.path)),out}async function openLspLocation(loc){let uri=vscode6.Uri.parse(loc.uri),range=new vscode6.Range(new vscode6.Position(Math.max(0,loc.range.start.line),Math.max(0,loc.range.start.character)),new vscode6.Position(Math.max(0,loc.range.end.line),Math.max(0,loc.range.end.character)));await vscode6.window.showTextDocument(uri,{selection:range,preview:!1})}var vscode7=__toESM(require("vscode")),fs3=__toESM(require("fs")),path6=__toESM(require("path"));var KNOWN_CBT_DME_NAMES=new Set(["tgstation.dme","novasector.dme","monkestation.dme","beestation.dme","yogstation.dme","fulpstation.dme","skyrat.dme","shiptest.dme","tianguan13.dme","tg13.dme"]),CBT_GUARD_RE=/#\s*(?:if\s+!?defined\s*\(\s*CBT\s*\)|ifndef\s+CBT\b|ifdef\s+CBT\b)|-DCBT\b/;function readHeadUtf8(filePath,maxBytes=65536){try{if(!fs3.existsSync(filePath)||!fs3.statSync(filePath).isFile())return"";let buf=fs3.readFileSync(filePath);return buf.subarray(0,Math.min(buf.length,maxBytes)).toString("utf8")}catch{return""}}function detectsSs13Cbt(dmePath){if(!dmePath)return!1;let baseName=path6.basename(dmePath).toLowerCase();if(KNOWN_CBT_DME_NAMES.has(baseName))return!0;let dmeDir=path6.dirname(dmePath),probes=[dmePath,path6.join(dmeDir,"code","_compile_options.dm"),path6.join(dmeDir,"code","__DEFINES","_compile_options.dm"),path6.join(dmeDir,"code","__DEFINES","compile_options.dm"),path6.join(dmeDir,"tools","build","build.ts")];for(let probe of probes){let text=readHeadUtf8(probe);if(text&&CBT_GUARD_RE.test(text))return!0}return!1}function readDmrunJsonDefinesList(dmeDir){let cfgPath=path6.join(dmeDir,"dmrun.json");try{if(!fs3.existsSync(cfgPath))return[];let parsed=JSON.parse(fs3.readFileSync(cfgPath,"utf8"));return Array.isArray(parsed.defines)?parsed.defines.filter(item=>typeof item=="string").map(s=>s.trim()).filter(Boolean):[]}catch{return[]}}function resolveEffectiveDefines(dmePath,configuredDefines,autoDetectDefines=!0){let configured=configuredDefines.map(s=>s.trim()).filter(Boolean),fromDmrunJson=dmePath?readDmrunJsonDefinesList(path6.dirname(dmePath)):[],seenKeys=new Set,effective=[],pushUnique=spec=>{let key=spec.split("=")[0].trim();!key||seenKeys.has(key)||(seenKeys.add(key),effective.push(spec))};for(let d of configured)pushUnique(d);for(let d of fromDmrunJson)pushUnique(d);let autoDetected=[];return autoDetectDefines&&detectsSs13Cbt(dmePath)&&!seenKeys.has("CBT")&&(autoDetected.push("CBT"),pushUnique("CBT")),{configured,fromDmrunJson,autoDetected,effective}}function extractPortTag(rawUrl,fallback){try{let u=new URL(rawUrl);return u.port?`:${u.port}`:u.protocol==="https:"?":443":":80"}catch{return fallback}}var DmControlCenterProvider=class{_onDidChangeTreeData=new vscode7.EventEmitter;onDidChangeTreeData=this._onDidChangeTreeData.event;getSnapshot;constructor(getSnapshot){this.getSnapshot=getSnapshot}refresh(){this._onDidChangeTreeData.fire()}getTreeItem(element){let collapsible=element.kind==="section"?vscode7.TreeItemCollapsibleState.Expanded:vscode7.TreeItemCollapsibleState.None,item=new vscode7.TreeItem(element.label,collapsible);return item.id=element.id,item.description=element.description??"",item.tooltip=element.tooltip??element.label,item.iconPath=new vscode7.ThemeIcon(element.icon),item.contextValue=element.kind,element.command&&(item.command={command:element.command,title:element.label,arguments:element.args}),item}getChildren(element){if(element)return element.children??[];let snap=this.getSnapshot(),dmeLabel=snap.primaryDme?path6.basename(snap.primaryDme):t("panel.noDme"),defineDesc=snap.defines.effective.length>0?snap.defines.effective.map(d=>snap.defines.autoDetected.includes(d)?`${d} (${t("panel.autoTag")})`:d).join(", "):t("panel.none"),lspDesc=snap.lspState==="running"?t("panel.lspRunning"):snap.lspState==="starting"?t("panel.lspStarting"):snap.lspFound?t("panel.lspStopped"):t("panel.lspMissing"),lspIcon=snap.lspState==="running"?"pass-filled":snap.lspState==="starting"?"sync~spin":"warning",worldPort=extractPortTag(snap.serverAdminUrl,":8380"),studioPort=extractPortTag(snap.studioUrl,":8400"),browserTag=snap.webClientTarget==="simpleBrowser"?t("panel.browserBuiltin"):t("panel.browserExternal"),actionsSection={kind:"section",id:"sec:actions",label:t("panel.secActions"),icon:"rocket",children:[{kind:"action",id:"act:runWorld",label:t("panel.actRunWorld"),description:snap.primaryDme?`${path6.basename(snap.primaryDme)} \xB7 ${worldPort}`:worldPort,tooltip:`${t("panel.actRunWorldTip")}
${snap.serverAdminUrl}`,icon:"play",command:"dmrun.runWorld"},{kind:"action",id:"act:openWebClient",label:t("panel.actOpenWebClient"),description:`${worldPort} \xB7 ${browserTag}`,tooltip:`${t("panel.actOpenWebClientTip")}
${snap.serverAdminUrl}`,icon:"browser",command:"dmrun.openWebClient"},{kind:"action",id:"act:debugWorld",label:t("panel.actDebugWorld"),description:`F5 \xB7 ${worldPort}`,tooltip:`${t("panel.actDebugWorldTip")}
${snap.serverAdminUrl}`,icon:"debug-alt",command:"dmrun.debugWorld"},{kind:"action",id:"act:hotReload",label:t("panel.actHotReload"),description:"Ctrl+Alt+R",tooltip:`${snap.serverAdminUrl}/admin/reload`,icon:"flame",command:"dmrun.hotReload"},{kind:"action",id:"act:openStudio",label:t("panel.actOpenStudio"),description:`Ctrl+Alt+S \xB7 ${studioPort}`,tooltip:snap.studioUrl,icon:"globe",command:"dmrun.openStudio"}]},envSection={kind:"section",id:"sec:env",label:t("panel.secEnv"),icon:"tools",children:[{kind:"status",id:"env:dme",label:t("panel.envDme"),description:dmeLabel,tooltip:snap.primaryDme??t("panel.noDme"),icon:"file-code",command:"dmrun.selectDme"},{kind:"status",id:"env:defines",label:t("panel.envDefines"),description:defineDesc,tooltip:t("panel.envDefinesTip"),icon:"symbol-constant",command:"dmrun.openSettings"},{kind:"status",id:"env:worldPort",label:t("panel.envWorldPort"),description:worldPort,tooltip:`${snap.serverAdminUrl}
${t("panel.envPortTip")}`,icon:"plug",command:"dmrun.setWorldPort"},{kind:"status",id:"env:studioPort",label:t("panel.envStudioPort"),description:studioPort,tooltip:`${snap.studioUrl}
${t("panel.envPortTip")}`,icon:"plug",command:"dmrun.setStudioPort"},{kind:"status",id:"env:lsp",label:t("panel.envLsp"),description:snap.lspDetail?`${lspDesc} (${snap.lspDetail})`:lspDesc,tooltip:snap.lspFound?t("panel.envLspRestartTip"):t("panel.actSettings"),icon:lspIcon,command:snap.lspFound?"dmrun.restartLsp":"dmrun.openSettings"},{kind:"action",id:"act:restartLsp",label:t("panel.actRestartLsp"),icon:"refresh",command:"dmrun.restartLsp"},{kind:"action",id:"act:settings",label:t("panel.actSettings"),icon:"gear",command:"dmrun.openSettings"}]};return[actionsSection,envSection]}};var import_child_process4=require("child_process"),crypto4=__toESM(require("crypto")),fs4=__toESM(require("fs")),https2=__toESM(require("https")),os=__toESM(require("os")),path7=__toESM(require("path"));function getVscodePlatformTarget(platform=process.platform,arch=process.arch){if(platform==="win32"){if(arch==="x64")return"win32-x64";if(arch==="arm64")return"win32-arm64"}else if(platform==="darwin"){if(arch==="x64")return"darwin-x64";if(arch==="arm64")return"darwin-arm64"}else if(platform==="linux"){if(arch==="x64")return"linux-x64";if(arch==="arm64")return"linux-arm64"}return null}function executableName(binName,platform=process.platform){return platform==="win32"&&!binName.toLowerCase().endsWith(".exe")?`${binName}.exe`:binName}function expandUserPath(raw,workspaceRoot,homeDir=os.homedir(),env4=process.env){let trimmed=raw.trim();if(!trimmed)return"";let expanded=trimmed;return workspaceRoot&&(expanded=expanded.replace(/\$\{workspaceFolder\}/g,workspaceRoot)),expanded=expanded.replace(/%([A-Za-z_][A-Za-z0-9_]*)%/g,(m,k)=>env4[k]??m),expanded=expanded.replace(/\$\{env:([A-Za-z_][A-Za-z0-9_]*)\}/g,(m,k)=>env4[k]??m),expanded==="~"?homeDir:expanded.startsWith("~/")||expanded.startsWith("~\\")?path7.join(homeDir,expanded.slice(2)):expanded}function ensureExecutableBit(filePath,platform=process.platform){try{if(!fs4.statSync(filePath).isFile())return!1;if(platform==="win32")return!0;try{return fs4.accessSync(filePath,fs4.constants.X_OK),!0}catch{try{return fs4.chmodSync(filePath,493),fs4.accessSync(filePath,fs4.constants.X_OK),!0}catch{return!1}}}catch{return!1}}function getOsDefaultInstallDirs(platform=process.platform,env4=process.env,homeDir=os.homedir()){let dirs=[],push=p=>{p&&p.trim()&&dirs.push(p.trim())};return env4.DMRUN_CLIENT_HOME&&(push(env4.DMRUN_CLIENT_HOME),push(path7.join(env4.DMRUN_CLIENT_HOME,"bin"))),platform==="win32"?(env4.LOCALAPPDATA&&(push(path7.join(env4.LOCALAPPDATA,"DMRun")),push(path7.join(env4.LOCALAPPDATA,"DMRun","bin")),push(path7.join(env4.LOCALAPPDATA,"Programs","DMRun"))),env4.ProgramFiles&&(push(path7.join(env4.ProgramFiles,"DMRun")),push(path7.join(env4.ProgramFiles,"DMRun","bin"))),push(path7.join(homeDir,".cargo","bin"))):platform==="darwin"?(push("/Applications/DMRun.app/Contents/MacOS"),push(path7.join(homeDir,"Applications","DMRun.app","Contents","MacOS")),push(path7.join(homeDir,".local","bin")),push(path7.join(homeDir,".cargo","bin")),push("/opt/homebrew/bin"),push("/usr/local/bin")):(push(path7.join(homeDir,".local","bin")),push(path7.join(homeDir,".cargo","bin")),push("/opt/dmrun"),push("/opt/dmrun/bin"),push("/usr/local/bin")),dirs}function resolveBinaryCrossPlatform(opts){let platform=opts.platform??process.platform,arch=opts.arch??process.arch,env4=opts.env??process.env,homeDir=opts.homeDir??os.homedir(),exeName=executableName(opts.binName,platform),pathApi=platform==="win32"?path7.win32:path7,rawConfigured=opts.configuredPath.trim(),expanded=!rawConfigured||rawConfigured.toLowerCase()==="builtin"?"":expandUserPath(rawConfigured,opts.workspaceRoots[0],homeDir,env4);if(expanded){if(ensureExecutableBit(expanded,platform))return expanded;if(pathApi.isAbsolute(expanded))return null}if(opts.extensionPath){let target=getVscodePlatformTarget(platform,arch),bundledCandidates=[];target&&bundledCandidates.push(path7.join(opts.extensionPath,"bin",target,exeName)),bundledCandidates.push(path7.join(opts.extensionPath,"bin",exeName));for(let cand of bundledCandidates)if(ensureExecutableBit(cand,platform))return cand}if(opts.globalStoragePath){let managed=path7.join(opts.globalStoragePath,"bin",exeName);if(ensureExecutableBit(managed,platform))return managed}let candidateBases=new Set;for(let root of opts.workspaceRoots){candidateBases.add(root);let parent=path7.dirname(root);candidateBases.add(parent);let siblingDmrun=path7.join(parent,"dmrun");fs4.existsSync(siblingDmrun)&&candidateBases.add(siblingDmrun)}let relativeTargets=[path7.join("target","release",exeName),path7.join("target","fast-release",exeName),path7.join("target","dev-fast",exeName),path7.join("target","debug",exeName),path7.join("server","target","release",exeName),path7.join("server","target","fast-release",exeName),path7.join("server","target","dev-fast",exeName),path7.join("server","target","debug",exeName),path7.join("tools","dm-lsp","target","release",exeName),path7.join("tools","dm-lsp","target","fast-release",exeName),path7.join("tools","dm-lsp","target","dev-fast",exeName),path7.join("tools","dm-lsp","target","debug",exeName)];for(let base of candidateBases)for(let rel of relativeTargets){let full=path7.join(base,rel);if(ensureExecutableBit(full,platform))return full}for(let dir of getOsDefaultInstallDirs(platform,env4,homeDir)){let full=path7.join(dir,exeName);if(ensureExecutableBit(full,platform))return full}let envPath=env4.PATH??env4.Path??"",delim=platform==="win32"?";":":";for(let dir of envPath.split(delim)){if(!dir)continue;let full=path7.join(dir,exeName);if(ensureExecutableBit(full,platform))return full}return null}function shellQuoteForPlatform(arg,platform=process.platform){return platform==="win32"?/^[A-Za-z0-9_./:\\=-]+$/.test(arg)?arg:`"${arg.replace(/"/g,'\\"')}"`:/^[A-Za-z0-9_./:=+-]+$/.test(arg)?arg:`'${arg.replace(/'/g,"'\\''")}'`}function formatTerminalCommand(bin,args,platform=process.platform,shellHint){let quotedBin=shellQuoteForPlatform(bin,platform),quotedArgs=args.map(a=>shellQuoteForPlatform(a,platform));if(platform==="win32"&&quotedBin.startsWith('"')){let lowerShell=(shellHint??"").toLowerCase();if(!(lowerShell.endsWith("cmd.exe")||lowerShell==="cmd"))return[`& ${quotedBin}`,...quotedArgs].join(" ")}return[quotedBin,...quotedArgs].join(" ")}function formatTerminalCommandWithEnv(bin,args,envVars,platform=process.platform,shellHint){let baseCmd=formatTerminalCommand(bin,args,platform,shellHint),entries=Object.entries(envVars).filter(([k])=>/^[A-Za-z_][A-Za-z0-9_]*$/.test(k));if(entries.length===0)return baseCmd;if(platform==="win32"){let lowerShell=(shellHint??"").toLowerCase();return lowerShell.endsWith("cmd.exe")||lowerShell==="cmd"?`${entries.map(([k,v])=>`set "${k}=${v.replace(/"/g,"")}"`).join(" && ")} && ${baseCmd}`:`${entries.map(([k,v])=>`$env:${k}='${v.replace(/'/g,"''")}'`).join("; ")}; ${baseCmd}`}return`${entries.map(([k,v])=>`${k}=${shellQuoteForPlatform(v,platform)}`).join(" ")} ${baseCmd}`}async function downloadToolchainFromGithub(opts){let platform=opts.platform??process.platform,arch=opts.arch??process.arch,target=getVscodePlatformTarget(platform,arch);if(!target)throw new Error(`Unsupported platform/arch: ${platform}-${arch}`);let repo=(opts.repo??"sernseek/dmrun").trim(),isWin=platform==="win32",expectedAssetName=isWin?`dmrun-lsp-${target}.zip`:`dmrun-lsp-${target}.tar.gz`;opts.onProgress?.(`Querying ${repo} releases for ${expectedAssetName}...`);let releases=await fetchJsonWithRedirects(`https://api.github.com/repos/${repo}/releases?per_page=20`),matchedRelease,matchedAsset;for(let rel of releases){let asset=(rel.assets??[]).find(a=>a.name===expectedAssetName);if(asset?.browser_download_url){matchedRelease=rel,matchedAsset=asset;break}}if(!matchedRelease||!matchedAsset?.browser_download_url)throw new Error(`Could not find prebuilt asset '${expectedAssetName}' in ${repo} GitHub Releases.`);let binDir=path7.join(opts.storageDir,"bin");fs4.mkdirSync(binDir,{recursive:!0});let tmpDir=fs4.mkdtempSync(path7.join(os.tmpdir(),"dmrun-toolchain-")),archivePath=path7.join(tmpDir,expectedAssetName);try{opts.onProgress?.(`Downloading ${expectedAssetName} (${matchedRelease.tag_name??"latest"})...`),await downloadFileWithRedirects(matchedAsset.browser_download_url,archivePath);let sumsAsset=(matchedRelease.assets??[]).find(a=>a.name==="SHA256SUMS.txt"||a.name==="dmrun-lsp-SHA256SUMS.txt");if(sumsAsset?.browser_download_url)try{let sumsText=await fetchTextWithRedirects(sumsAsset.browser_download_url),expectedHash=parseChecksumForFile(sumsText,expectedAssetName);if(expectedHash){let actualHash=sha256File(archivePath);if(actualHash.toLowerCase()!==expectedHash.toLowerCase())throw new Error(`SHA-256 mismatch for ${expectedAssetName}: expected ${expectedHash}, got ${actualHash}`)}}catch(err){if(err instanceof Error&&err.message.includes("SHA-256 mismatch"))throw err}let extractDir=path7.join(tmpDir,"extracted");fs4.mkdirSync(extractDir,{recursive:!0}),opts.onProgress?.(`Extracting ${expectedAssetName}...`),await extractArchive(archivePath,extractDir,isWin);let wantedNames=[executableName("dmrun-lsp",platform),executableName("dmrun-dap",platform)],installed=[];for(let exe of wantedNames){let found=findFileRecursive(extractDir,exe);if(found){let dest=path7.join(binDir,exe);fs4.copyFileSync(found,dest),ensureExecutableBit(dest,platform),installed.push(dest)}}if(installed.length===0)throw new Error(`Archive ${expectedAssetName} did not contain ${wantedNames[0]}`);return{binDir,tag:matchedRelease.tag_name??"latest",files:installed}}finally{try{fs4.rmSync(tmpDir,{recursive:!0,force:!0})}catch{}}}function parsePortOrUrlInput(raw,currentUrl){let trimmed=raw.trim();if(!trimmed)return null;if(/^\d{1,5}$/.test(trimmed)){let port=Number(trimmed);if(!Number.isInteger(port)||port<1||port>65535)return null;try{let parsed=new URL(currentUrl),host=parsed.hostname.includes(":")?`[${parsed.hostname}]`:parsed.hostname;return`${parsed.protocol}//${host}:${port}`}catch{return`http://127.0.0.1:${port}`}}try{let withScheme=/^https?:\/\//i.test(trimmed)?trimmed:`http://${trimmed}`,parsed=new URL(withScheme);return parsed.protocol!=="http:"&&parsed.protocol!=="https:"?null:parsed.toString().replace(/\/+$/,"")}catch{return null}}async function downloadRuntimeFromGithub(opts){let platform=opts.platform??process.platform,arch=opts.arch??process.arch,target=getVscodePlatformTarget(platform,arch);if(!target)throw new Error(`Unsupported platform/arch: ${platform}-${arch}`);let repo=(opts.repo??"sernseek/dmrun").trim(),runtimeAssetName=platform==="win32"?`dmrun-runtime-${target}.zip`:`dmrun-runtime-${target}.tar.gz`;opts.onProgress?.(`Querying ${repo} releases for ${runtimeAssetName}...`);let releases=await fetchJsonWithRedirects(`https://api.github.com/repos/${repo}/releases?per_page=30`),matchedRelease,matchedAsset,webClientAsset;for(let rel of releases){let asset=(rel.assets??[]).find(a=>a.name===runtimeAssetName);if(asset?.browser_download_url){matchedRelease=rel,matchedAsset=asset;break}}if(!matchedAsset&&target==="linux-x64")for(let rel of releases){let assets=rel.assets??[],eng=assets.find(a=>typeof a.name=="string"&&/^dmrun-engine-linux-x86_64-.*\.tar\.gz$/i.test(a.name)&&a.browser_download_url);if(eng){matchedRelease=rel,matchedAsset=eng,webClientAsset=assets.find(a=>typeof a.name=="string"&&/^dmrun-web-client-.*\.tar\.gz$/i.test(a.name)&&a.browser_download_url);break}}if(!matchedRelease||!matchedAsset?.browser_download_url||!matchedAsset.name)throw new Error(`No prebuilt DMRun runtime archive ('${runtimeAssetName}') found in ${repo} GitHub Releases.`);let binDir=path7.join(opts.storageDir,"bin");fs4.mkdirSync(binDir,{recursive:!0});let tmpDir=fs4.mkdtempSync(path7.join(os.tmpdir(),"dmrun-runtime-")),archivePath=path7.join(tmpDir,matchedAsset.name);try{opts.onProgress?.(`Downloading ${matchedAsset.name} (${matchedRelease.tag_name??"latest"})...`),await downloadFileWithRedirects(matchedAsset.browser_download_url,archivePath);let sumsAsset=(matchedRelease.assets??[]).find(a=>a.name==="SHA256SUMS.txt"||a.name==="dmrun-lsp-SHA256SUMS.txt"),sumsText="";if(sumsAsset?.browser_download_url)try{sumsText=await fetchTextWithRedirects(sumsAsset.browser_download_url);let expectedHash=parseChecksumForFile(sumsText,matchedAsset.name);if(expectedHash){let actualHash=sha256File(archivePath);if(actualHash.toLowerCase()!==expectedHash.toLowerCase())throw new Error(`SHA-256 mismatch for ${matchedAsset.name}: expected ${expectedHash}, got ${actualHash}`)}}catch(err){if(err instanceof Error&&err.message.includes("SHA-256 mismatch"))throw err}let extractDir=path7.join(tmpDir,"extracted");fs4.mkdirSync(extractDir,{recursive:!0}),opts.onProgress?.(`Extracting ${matchedAsset.name}...`),await extractArchive(archivePath,extractDir,matchedAsset.name.toLowerCase().endsWith(".zip"));let exe=executableName("dmrun",platform),foundBin=findFileRecursive(extractDir,exe);if(!foundBin)throw new Error(`Archive ${matchedAsset.name} did not contain ${exe}`);let destBin=path7.join(binDir,exe);fs4.copyFileSync(foundBin,destBin),ensureExecutableBit(destBin,platform);let webDir,foundStudioIndex=findDirContaining(extractDir,"web","index.html");foundStudioIndex&&(webDir=path7.join(binDir,"web"),fs4.rmSync(webDir,{recursive:!0,force:!0}),copyDirRecursive(foundStudioIndex,webDir));let clientDir,foundClientDir=findDirContaining(extractDir,"client","index.html");if(foundClientDir)clientDir=path7.join(binDir,"client"),fs4.rmSync(clientDir,{recursive:!0,force:!0}),copyDirRecursive(foundClientDir,clientDir);else if(webClientAsset?.browser_download_url&&webClientAsset.name){let webArchive=path7.join(tmpDir,webClientAsset.name);if(opts.onProgress?.(`Downloading ${webClientAsset.name}...`),await downloadFileWithRedirects(webClientAsset.browser_download_url,webArchive),sumsText){let expectedWebHash=parseChecksumForFile(sumsText,webClientAsset.name);if(expectedWebHash){let actualWebHash=sha256File(webArchive);if(actualWebHash.toLowerCase()!==expectedWebHash.toLowerCase())throw new Error(`SHA-256 mismatch for ${webClientAsset.name}: expected ${expectedWebHash}, got ${actualWebHash}`)}}clientDir=path7.join(binDir,"client"),fs4.rmSync(clientDir,{recursive:!0,force:!0}),fs4.mkdirSync(clientDir,{recursive:!0}),await extractArchive(webArchive,clientDir,webClientAsset.name.toLowerCase().endsWith(".zip"))}return{binDir,binPath:destBin,webDir,clientDir,tag:matchedRelease.tag_name??"latest"}}finally{try{fs4.rmSync(tmpDir,{recursive:!0,force:!0})}catch{}}}function findDirContaining(rootDir,dirName,sentinelFile){let lower=dirName.toLowerCase();for(let entry of fs4.readdirSync(rootDir,{withFileTypes:!0})){if(!entry.isDirectory())continue;let full=path7.join(rootDir,entry.name);if(entry.name.toLowerCase()===lower&&fs4.existsSync(path7.join(full,sentinelFile)))return full;let nested=findDirContaining(full,dirName,sentinelFile);if(nested)return nested}return null}function copyDirRecursive(src,dest){fs4.mkdirSync(dest,{recursive:!0});for(let entry of fs4.readdirSync(src,{withFileTypes:!0})){let s=path7.join(src,entry.name),d=path7.join(dest,entry.name);entry.isDirectory()?copyDirRecursive(s,d):entry.isFile()&&fs4.copyFileSync(s,d)}}function parseChecksumForFile(sumsText,fileName){for(let line of sumsText.split(/\r?\n/)){let trimmed=line.trim();if(!trimmed)continue;let m=/^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(trimmed);if(m&&path7.basename(m[2].trim())===fileName)return m[1].toLowerCase()}return null}function sha256File(filePath){let hash=crypto4.createHash("sha256");return hash.update(fs4.readFileSync(filePath)),hash.digest("hex")}function findFileRecursive(dir,targetName){let lower=targetName.toLowerCase();for(let entry of fs4.readdirSync(dir,{withFileTypes:!0})){let full=path7.join(dir,entry.name);if(entry.isFile()&&entry.name.toLowerCase()===lower)return full;if(entry.isDirectory()){let nested=findFileRecursive(full,targetName);if(nested)return nested}}return null}function extractArchive(archivePath,destDir,isZip){return new Promise((resolve2,reject)=>{isZip?(0,import_child_process4.execFile)("tar",["-xf",archivePath,"-C",destDir],{windowsHide:!0},tarErr=>{if(!tarErr){resolve2();return}(0,import_child_process4.execFile)("powershell.exe",["-NoProfile","-NonInteractive","-Command",`Expand-Archive -LiteralPath '${archivePath.replace(/'/g,"''")}' -DestinationPath '${destDir.replace(/'/g,"''")}' -Force`],{windowsHide:!0},psErr=>{psErr?reject(new Error(`Failed to extract ZIP archive: ${psErr.message}`)):resolve2()})}):(0,import_child_process4.execFile)("tar",["-xzf",archivePath,"-C",destDir],{windowsHide:!0},err=>{err?reject(new Error(`Failed to extract tar.gz archive: ${err.message}`)):resolve2()})})}function fetchTextWithRedirects(rawUrl,maxRedirects=5){return new Promise((resolve2,reject)=>{let req=https2.get(rawUrl,{headers:{"User-Agent":"vscode-dmrun",Accept:"application/vnd.github+json"},timeout:2e4},res=>{let status=res.statusCode??0;if(status>=300&&status<400&&res.headers.location&&maxRedirects>0){res.resume();let next=new URL(res.headers.location,rawUrl).toString();fetchTextWithRedirects(next,maxRedirects-1).then(resolve2,reject);return}let chunks=[];res.on("data",c=>chunks.push(c)),res.on("end",()=>{let text=Buffer.concat(chunks).toString("utf8");if(status<200||status>=300){reject(new Error(`HTTP ${status} fetching ${rawUrl}: ${text.slice(0,200)}`));return}resolve2(text)})});req.on("timeout",()=>req.destroy(new Error(`Timed out fetching ${rawUrl}`))),req.on("error",reject)})}async function fetchJsonWithRedirects(rawUrl){let text=await fetchTextWithRedirects(rawUrl);return JSON.parse(text)}function downloadFileWithRedirects(rawUrl,destPath,maxRedirects=5){return new Promise((resolve2,reject)=>{let req=https2.get(rawUrl,{headers:{"User-Agent":"vscode-dmrun"},timeout:6e4},res=>{let status=res.statusCode??0;if(status>=300&&status<400&&res.headers.location&&maxRedirects>0){res.resume();let next=new URL(res.headers.location,rawUrl).toString();downloadFileWithRedirects(next,destPath,maxRedirects-1).then(resolve2,reject);return}if(status<200||status>=300){res.resume(),reject(new Error(`HTTP ${status} downloading ${rawUrl}`));return}let out=fs4.createWriteStream(destPath);res.pipe(out),out.on("finish",()=>out.close(()=>resolve2())),out.on("error",reject)});req.on("timeout",()=>req.destroy(new Error(`Timed out downloading ${rawUrl}`))),req.on("error",reject)})}var DM_SELECTOR={scheme:"file",language:"dm"},DM_EXTENSIONS=new Set([".dm",".dme",".dmf",".dms"]),SEMANTIC_TOKEN_TYPES=["type","function","method","property","variable","parameter","macro","keyword"],SEMANTIC_TOKEN_MODIFIERS=["declaration","readonly","defaultLibrary","static"],activeClient=null,semanticTokensChangedEmitter=null,codeLensChangedEmitter=null,refreshDecorationsTimer=null;function scheduleEditorDecorationRefresh(delayMs=80){refreshDecorationsTimer&&clearTimeout(refreshDecorationsTimer),refreshDecorationsTimer=setTimeout(()=>{refreshDecorationsTimer=null,semanticTokensChangedEmitter?.fire(),codeLensChangedEmitter?.fire()},delayMs)}var outputChannel=null,diagnosticsCollection=null,statusBarItem=null,lastLspState="stopped",lastLspDetail="",controlCenterProvider=null,objectTreeProvider=null,assetsTreeProvider=null,unitTestController=null,atelierBridge=null,activeExtensionPath,activeGlobalStoragePath,callHierarchyWeakMap=new WeakMap,callHierarchyByKey=new Map;function callHierarchyKey(uri,name,line,character){return`${uri}|${name}|${line}:${character}`}function toVsCodeCallHierarchyItem(raw){let item=new vscode8.CallHierarchyItem(toVsCodeSymbolKind(raw.kind),raw.name,raw.detail??"",vscode8.Uri.parse(raw.uri),toVsCodeRange(raw.range),toVsCodeRange(raw.selectionRange));return item.data=raw.data,callHierarchyWeakMap.set(item,raw),callHierarchyByKey.size>4e3&&callHierarchyByKey.clear(),callHierarchyByKey.set(callHierarchyKey(raw.uri,raw.name,raw.selectionRange.start.line,raw.selectionRange.start.character),raw),item}function toLspCallHierarchyItem(item){let exact=callHierarchyWeakMap.get(item);if(exact)return exact;let key=callHierarchyKey(item.uri.toString(),item.name,item.selectionRange.start.line,item.selectionRange.start.character),cached=callHierarchyByKey.get(key);return cached||{name:item.name,kind:Number(item.kind)+1,detail:item.detail,uri:item.uri.toString(),range:fromVsCodeRange(item.range),selectionRange:fromVsCodeRange(item.selectionRange),data:item.data}}function fromVsCodeRange(range){return{start:{line:range.start.line,character:range.start.character},end:{line:range.end.line,character:range.end.character}}}function fromVsCodeDiagnostic(d){let code=typeof d.code=="object"&&d.code!==null&&"value"in d.code?d.code.value:d.code;return{range:fromVsCodeRange(d.range),severity:typeof d.severity=="number"?Number(d.severity)+1:1,source:d.source,code,message:d.message}}function toVsCodeCodeAction(raw){let kind;raw.kind&&typeof vscode8.CodeActionKind=="function"&&(raw.kind==="quickfix"&&vscode8.CodeActionKind.QuickFix?kind=vscode8.CodeActionKind.QuickFix:raw.kind==="refactor.extract"&&vscode8.CodeActionKind.RefactorExtract?kind=vscode8.CodeActionKind.RefactorExtract:kind=new vscode8.CodeActionKind(raw.kind));let action=new vscode8.CodeAction(raw.title,kind);if(raw.isPreferred&&(action.isPreferred=!0),raw.edit?.changes){let wsEdit=new vscode8.WorkspaceEdit;for(let[uriStr,edits]of Object.entries(raw.edit.changes)){let uri=vscode8.Uri.parse(uriStr);for(let te of edits)wsEdit.replace(uri,toVsCodeRange(te.range),te.newText)}action.edit=wsEdit}return raw.command&&(action.command={title:raw.command.title,command:raw.command.command,arguments:raw.command.arguments}),Array.isArray(raw.diagnostics)&&raw.diagnostics.length>0&&(action.diagnostics=raw.diagnostics.map(toVsCodeDiagnostic)),action}async function activate(context){if(activeExtensionPath=context.extensionPath,activeGlobalStoragePath=context.globalStorageUri?.fsPath,outputChannel=vscode8.window.createOutputChannel("DMRun"),diagnosticsCollection=vscode8.languages.createDiagnosticCollection("dmrun"),statusBarItem=vscode8.window.createStatusBarItem(vscode8.StatusBarAlignment.Right,100),statusBarItem.command="dmrun.openStudio",updateStatusBar("stopped"),statusBarItem.show(),context.subscriptions.push(outputChannel,diagnosticsCollection,statusBarItem),context.subscriptions.push(vscode8.languages.registerCompletionItemProvider(DM_SELECTOR,{async provideCompletionItems(document,position,token,contextArg){if(activeClient?.isRunning)try{let list=await activeClient.completionList(document.uri.toString(),position.line,position.character,contextArg.triggerCharacter,token),mapped=list.items.map(toVsCodeCompletionItem);return typeof vscode8.CompletionList=="function"?new vscode8.CompletionList(mapped,list.isIncomplete):mapped}catch(err){logError("completion",err);return}}},"/",".",":",'"',"'"),vscode8.languages.registerDefinitionProvider(DM_SELECTOR,{async provideDefinition(document,position,token){if(activeClient?.isRunning)try{let res=await activeClient.definition(document.uri.toString(),position.line,position.character,token);return res?Array.isArray(res)?res.map(toVsCodeLocation):toVsCodeLocation(res):void 0}catch(err){logError("definition",err);return}}}),vscode8.languages.registerHoverProvider(DM_SELECTOR,{async provideHover(document,position,token){if(activeClient?.isRunning)try{let res=await activeClient.hover(document.uri.toString(),position.line,position.character,token);if(!res||!res.contents)return;let markdownText=typeof res.contents=="string"?res.contents:res.contents.value??"";if(!markdownText)return;let md=new vscode8.MarkdownString(markdownText);return md.isTrusted=!0,md.supportHtml=!0,new vscode8.Hover(md,res.range?toVsCodeRange(res.range):void 0)}catch(err){logError("hover",err);return}}}),vscode8.languages.registerDocumentSymbolProvider(DM_SELECTOR,{async provideDocumentSymbols(document,token){if(activeClient?.isRunning)try{return(await activeClient.documentSymbol(document.uri.toString(),token)).map(toVsCodeDocumentSymbol)}catch(err){logError("documentSymbol",err);return}}}),vscode8.languages.registerWorkspaceSymbolProvider({async provideWorkspaceSymbols(query,token){if(activeClient?.isRunning)try{return(await activeClient.workspaceSymbol(query,token)).map(s=>new vscode8.SymbolInformation(s.name,toVsCodeSymbolKind(s.kind),s.containerName??"",toVsCodeLocation(s.location)))}catch(err){logError("workspaceSymbol",err);return}}}),vscode8.languages.registerInlayHintsProvider(DM_SELECTOR,{provideInlayHints(document,range){return getConfig().get("enableInlayHints",!0)?computePreprocessorInlayHints(document,range):[]}})),typeof vscode8.languages.registerReferenceProvider=="function"&&context.subscriptions.push(vscode8.languages.registerReferenceProvider(DM_SELECTOR,{async provideReferences(document,position,ctx,token){if(activeClient?.isRunning)try{return(await activeClient.references(document.uri.toString(),position.line,position.character,ctx.includeDeclaration,token)).map(toVsCodeLocation)}catch(err){logError("references",err);return}}})),typeof vscode8.languages.registerImplementationProvider=="function"&&context.subscriptions.push(vscode8.languages.registerImplementationProvider(DM_SELECTOR,{async provideImplementation(document,position,token){if(activeClient?.isRunning)try{return(await activeClient.implementation(document.uri.toString(),position.line,position.character,token)).map(toVsCodeLocation)}catch(err){logError("implementation",err);return}}})),typeof vscode8.languages.registerTypeDefinitionProvider=="function"&&context.subscriptions.push(vscode8.languages.registerTypeDefinitionProvider(DM_SELECTOR,{async provideTypeDefinition(document,position,token){if(activeClient?.isRunning)try{let res=await activeClient.typeDefinition(document.uri.toString(),position.line,position.character,token);return res?Array.isArray(res)?res.map(toVsCodeLocation):toVsCodeLocation(res):void 0}catch(err){logError("typeDefinition",err);return}}})),typeof vscode8.languages.registerSignatureHelpProvider=="function"&&context.subscriptions.push(vscode8.languages.registerSignatureHelpProvider(DM_SELECTOR,{async provideSignatureHelp(document,position,token){if(activeClient?.isRunning)try{let res=await activeClient.signatureHelp(document.uri.toString(),position.line,position.character,token);if(!res||!Array.isArray(res.signatures)||res.signatures.length===0)return;let help=new vscode8.SignatureHelp;return help.activeSignature=res.activeSignature??0,help.activeParameter=res.activeParameter??0,help.signatures=res.signatures.map(s=>{let doc=typeof s.documentation=="string"?s.documentation:s.documentation?.value?new vscode8.MarkdownString(s.documentation.value):void 0,info=new vscode8.SignatureInformation(s.label,doc);return info.parameters=(s.parameters??[]).map(p=>new vscode8.ParameterInformation(p.label,typeof p.documentation=="string"?p.documentation:p.documentation?.value)),info}),help}catch(err){logError("signatureHelp",err);return}}},"(",",")),typeof vscode8.languages.registerRenameProvider=="function"&&context.subscriptions.push(vscode8.languages.registerRenameProvider(DM_SELECTOR,{async prepareRename(document,position,token){if(!activeClient?.isRunning)return;let res=await activeClient.prepareRename(document.uri.toString(),position.line,position.character,token);if(res?.range)return{range:toVsCodeRange(res.range),placeholder:res.placeholder??""}},async provideRenameEdits(document,position,newName,token){if(activeClient?.isRunning)try{let res=await activeClient.rename(document.uri.toString(),position.line,position.character,newName,token);if(!res?.changes)return;let edit=new vscode8.WorkspaceEdit;for(let[uriStr,edits]of Object.entries(res.changes)){let uri=vscode8.Uri.parse(uriStr);for(let te of edits)edit.replace(uri,toVsCodeRange(te.range),te.newText)}return edit}catch(err){logError("rename",err);return}}})),typeof vscode8.languages.registerDocumentSemanticTokensProvider=="function"){let legend=new vscode8.SemanticTokensLegend(SEMANTIC_TOKEN_TYPES,SEMANTIC_TOKEN_MODIFIERS);semanticTokensChangedEmitter=new vscode8.EventEmitter,context.subscriptions.push(semanticTokensChangedEmitter),context.subscriptions.push(vscode8.languages.registerDocumentSemanticTokensProvider(DM_SELECTOR,{onDidChangeSemanticTokens:semanticTokensChangedEmitter.event,async provideDocumentSemanticTokens(document,token){if(!(!activeClient?.isRunning||!getConfig().get("enableSemanticTokens",!0)))try{let data=await activeClient.semanticTokensFull(document.uri.toString(),token);return data.length===0?void 0:new vscode8.SemanticTokens(new Uint32Array(data))}catch(err){logError("semanticTokens",err);return}}},legend))}if(typeof vscode8.languages.registerCodeLensProvider=="function"&&(codeLensChangedEmitter=new vscode8.EventEmitter,context.subscriptions.push(codeLensChangedEmitter),context.subscriptions.push(vscode8.languages.registerCodeLensProvider(DM_SELECTOR,{onDidChangeCodeLenses:codeLensChangedEmitter.event,async provideCodeLenses(document,token){if(!activeClient?.isRunning||!getConfig().get("enableCodeLens",!0))return[];try{return(await activeClient.codeLens(document.uri.toString(),token)).map(l=>new vscode8.CodeLens(toVsCodeRange(l.range),l.command?{title:l.command.title,command:l.command.command,arguments:l.command.arguments}:void 0))}catch(err){return logError("codeLens",err),[]}}}))),typeof vscode8.languages.registerDocumentLinkProvider=="function"&&context.subscriptions.push(vscode8.languages.registerDocumentLinkProvider(DM_SELECTOR,{async provideDocumentLinks(document,token){if(!activeClient?.isRunning)return[];try{return(await activeClient.documentLink(document.uri.toString(),token)).map(l=>{let dl=new vscode8.DocumentLink(toVsCodeRange(l.range),l.target?vscode8.Uri.parse(l.target):void 0);return l.tooltip&&(dl.tooltip=l.tooltip),dl})}catch(err){return logError("documentLink",err),[]}}})),typeof vscode8.languages.registerDocumentFormattingEditProvider=="function"&&context.subscriptions.push(vscode8.languages.registerDocumentFormattingEditProvider(DM_SELECTOR,{async provideDocumentFormattingEdits(document,options,token){if(!activeClient?.isRunning)return[];try{return(await activeClient.formatDocument(document.uri.toString(),{tabSize:options.tabSize,insertSpaces:options.insertSpaces},token)).map(te=>vscode8.TextEdit.replace(toVsCodeRange(te.range),te.newText))}catch(err){return logError("formatting",err),[]}}})),typeof vscode8.languages.registerDocumentRangeFormattingEditProvider=="function"&&context.subscriptions.push(vscode8.languages.registerDocumentRangeFormattingEditProvider(DM_SELECTOR,{async provideDocumentRangeFormattingEdits(document,range,options,token){if(!activeClient?.isRunning)return[];try{return(await activeClient.formatRange(document.uri.toString(),fromVsCodeRange(range),{tabSize:options.tabSize,insertSpaces:options.insertSpaces},token)).map(te=>vscode8.TextEdit.replace(toVsCodeRange(te.range),te.newText))}catch(err){return logError("rangeFormatting",err),[]}}})),typeof vscode8.languages.registerCodeActionsProvider=="function"){let providedKinds=typeof vscode8.CodeActionKind=="function"?[vscode8.CodeActionKind.QuickFix,vscode8.CodeActionKind.RefactorExtract].filter(Boolean):void 0;context.subscriptions.push(vscode8.languages.registerCodeActionsProvider(DM_SELECTOR,{async provideCodeActions(document,range,ctx,token){if(!activeClient?.isRunning)return[];try{let lspDiags=(ctx.diagnostics??[]).map(fromVsCodeDiagnostic);return(await activeClient.codeAction(document.uri.toString(),fromVsCodeRange(range),lspDiags,token)).map(toVsCodeCodeAction)}catch(err){return logError("codeAction",err),[]}}},providedKinds&&providedKinds.length>0?{providedCodeActionKinds:providedKinds}:void 0))}if(typeof vscode8.languages.registerCallHierarchyProvider=="function"&&context.subscriptions.push(vscode8.languages.registerCallHierarchyProvider(DM_SELECTOR,{async prepareCallHierarchy(document,position,token){if(activeClient?.isRunning)try{let items=await activeClient.prepareCallHierarchy(document.uri.toString(),position.line,position.character,token);return!items||items.length===0?void 0:items.map(toVsCodeCallHierarchyItem)}catch(err){logError("prepareCallHierarchy",err);return}},async provideCallHierarchyIncomingCalls(item,token){if(!activeClient?.isRunning)return[];try{return(await activeClient.incomingCalls(toLspCallHierarchyItem(item),token)).map(c=>new vscode8.CallHierarchyIncomingCall(toVsCodeCallHierarchyItem(c.from),c.fromRanges.map(toVsCodeRange)))}catch(err){return logError("incomingCalls",err),[]}},async provideCallHierarchyOutgoingCalls(item,token){if(!activeClient?.isRunning)return[];try{return(await activeClient.outgoingCalls(toLspCallHierarchyItem(item),token)).map(c=>new vscode8.CallHierarchyOutgoingCall(toVsCodeCallHierarchyItem(c.to),c.fromRanges.map(toVsCodeRange)))}catch(err){return logError("outgoingCalls",err),[]}}})),unitTestController=new DmUnitTestController({discoverUnitTests:async()=>activeClient?.isRunning?await activeClient.unitTests():null,resolveRunConfig:async()=>{let roots=getWorkspaceRoots(),dmePath=resolvePrimaryDme(roots);if(!dmePath)return null;let dmrunBin=await ensureDmrunBinary();if(!dmrunBin)return null;let cfg=getConfig(),definesInfo=resolveEffectiveDefines(dmePath,cfg.get("defines",[])??[],cfg.get("autoDetectDefines",!0));return{dmrunBin,dmePath,defines:definesInfo.effective,cwd:path8.dirname(dmePath)}},startDebugTest:async testInfo=>{let roots=getWorkspaceRoots(),dmePath=resolvePrimaryDme(roots);if(!dmePath||typeof vscode8.debug?.startDebugging!="function")return;let cfg=getConfig(),definesInfo=resolveEffectiveDefines(dmePath,cfg.get("defines",[])??[],cfg.get("autoDetectDefines",!0)),defs=Array.from(new Set([...definesInfo.effective,"UNIT_TESTS"])),folder=vscode8.workspace.workspaceFolders?.[0];await vscode8.debug.startDebugging(folder,{type:"dmrun",request:"launch",name:`DMRun Test: ${testInfo.name}`,program:dmePath,defines:defs,lenient:detectsSs13Cbt(dmePath),headless:!0,fast:!0,stopOnEntry:!0,trace:[`${testInfo.type_path}/Run`]})},log:msg=>log(msg)}),context.subscriptions.push(unitTestController),atelierBridge=new AtelierBridge({getClient:()=>activeClient,resolveLspBin:()=>resolveBinary(getConfig().get("lspPath",""),"dmrun-lsp")}),typeof vscode8.window.registerCustomEditorProvider=="function"){let dmiProvider=new DmiEditorProvider({bridge:atelierBridge,getWorkspaceRoots,onHotReloadRequested:async filePath=>{await handleHotReload(filePath)}}),dmmViewer=new DmmReadonlyEditorProvider(createDmmPreviewHost(atelierBridge));context.subscriptions.push(vscode8.window.registerCustomEditorProvider(DmiEditorProvider.viewType,dmiProvider,{webviewOptions:{retainContextWhenHidden:!0},supportsMultipleEditorsPerDocument:!1}),vscode8.window.registerCustomEditorProvider(DmmReadonlyEditorProvider.viewType,dmmViewer,{webviewOptions:{retainContextWhenHidden:!0},supportsMultipleEditorsPerDocument:!0}))}if(typeof vscode8.window.createTreeView=="function"){controlCenterProvider=new DmControlCenterProvider(()=>buildControlCenterSnapshot()),objectTreeProvider=new DmObjectTreeProvider(()=>activeClient),assetsTreeProvider=new DmAssetsTreeProvider(atelierBridge,getWorkspaceRoots);let controlView=vscode8.window.createTreeView("dmrun.controlCenter",{treeDataProvider:controlCenterProvider,showCollapseAll:!1}),objView=vscode8.window.createTreeView("dmrun.objectTree",{treeDataProvider:objectTreeProvider,showCollapseAll:!0}),assetsView=vscode8.window.createTreeView("dmrun.assets",{treeDataProvider:assetsTreeProvider,showCollapseAll:!0});context.subscriptions.push(controlView,objView,assetsView)}context.subscriptions.push(vscode8.workspace.onDidOpenTextDocument(doc=>{isDmDocument(doc)&&activeClient?.didOpen(doc.uri.toString(),doc.languageId,doc.version,doc.getText())}),vscode8.workspace.onDidChangeTextDocument(event=>{isDmDocument(event.document)&&event.contentChanges.length>0&&activeClient?.didChange(event.document.uri.toString(),event.document.version,event.document.getText())}),vscode8.workspace.onDidSaveTextDocument(doc=>{isDmDocument(doc)&&(activeClient?.didSave(doc.uri.toString(),doc.getText()),objectTreeProvider?.refresh(),unitTestController?.refresh())}),vscode8.workspace.onDidCloseTextDocument(doc=>{isDmDocument(doc)&&activeClient?.didClose(doc.uri.toString())}),vscode8.workspace.onDidChangeConfiguration(event=>{event.affectsConfiguration("dmrun.lspPath")||event.affectsConfiguration("dmrun.dmePath")||event.affectsConfiguration("dmrun.defines")||event.affectsConfiguration("dmrun.autoDetectDefines")||event.affectsConfiguration("dmrun.reparseMode")||event.affectsConfiguration("dmrun.validateIconStates")||event.affectsConfiguration("dmrun.engineSourcePeek")||event.affectsConfiguration("dmrun.engineSourcePath")||event.affectsConfiguration("dmrun.trace.server")?(controlCenterProvider?.refresh(),restartLanguageServer(!1)):(event.affectsConfiguration("dmrun.studioUrl")||event.affectsConfiguration("dmrun.serverAdminUrl")||event.affectsConfiguration("dmrun.webClientTarget")||event.affectsConfiguration("dmrun.binPath")||event.affectsConfiguration("dmrun.language"))&&(updateStatusBar(lastLspState,lastLspDetail),controlCenterProvider?.refresh(),objectTreeProvider?.refresh(),assetsTreeProvider?.refresh(),event.affectsConfiguration("dmrun.language")&&restartLanguageServer(!1))})),context.subscriptions.push(vscode8.debug.registerDebugAdapterDescriptorFactory("dmrun",{createDebugAdapterDescriptor(_session){let dapPath=resolveBinary(getConfig().get("dapPath",""),"dmrun-dap");if(!dapPath){vscode8.window.showErrorMessage(t("dap.notFound"));return}return log(`[dap] launching adapter: ${dapPath}`),new vscode8.DebugAdapterExecutable(dapPath,[])}}),vscode8.debug.registerDebugConfigurationProvider("dmrun",{provideDebugConfigurations(folder){let roots=folder?[folder.uri.fsPath]:getWorkspaceRoots(),dme=resolvePrimaryDme(roots),autoDetect=getConfig().get("autoDetectDefines",!0),definesInfo=resolveEffectiveDefines(dme,getConfig().get("defines",[])??[],autoDetect),isCbt=detectsSs13Cbt(dme);return[{type:"dmrun",request:"launch",name:"DMRun: Launch World",program:dme??"${workspaceFolder}/hello.dme",defines:definesInfo.effective,lenient:isCbt,headless:!1,httpPort:8380,stopOnEntry:!1}]},resolveDebugConfiguration(folder,config){let roots=folder?[folder.uri.fsPath]:getWorkspaceRoots(),autoDetect=getConfig().get("autoDetectDefines",!0);if(!config.type&&!config.request&&!config.name){let primary=resolvePrimaryDme(roots),definesInfo=resolveEffectiveDefines(primary,getConfig().get("defines",[])??[],autoDetect),isCbt=detectsSs13Cbt(primary);config.type="dmrun",config.request="launch",config.name="DMRun: Launch World",config.program=primary??"${workspaceFolder}/hello.dme",config.defines=definesInfo.effective,config.lenient=isCbt,config.headless=!1,config.httpPort=8380}else if(autoDetect&&typeof config.program=="string"){let resolvedProg=expandPathVars(config.program,roots[0]),existing=Array.isArray(config.defines)?config.defines.filter(d=>typeof d=="string"):[],merged=resolveEffectiveDefines(resolvedProg,existing,!0);config.defines=merged.effective,config.lenient===void 0&&detectsSs13Cbt(resolvedProg)&&(config.lenient=!0)}if(!config.dmrunBin){let bin=resolveBinary(getConfig().get("binPath",""),"dmrun");bin&&(config.dmrunBin=bin)}let cfg=getConfig();if(config.jit===void 0){let jitMode=cfg.get("jit","on");jitMode==="on"?config.jit=!0:jitMode==="off"&&(config.jit=!1)}if(config.jitThreshold===void 0){let thresh=cfg.get("jitThreshold",64);typeof thresh=="number"&&Number.isInteger(thresh)&&thresh>=1&&thresh!==64&&(config.jitThreshold=thresh)}let configuredExtraArgs=cfg.get("extraRunArgs",[])??[];config.extraArgs===void 0&&configuredExtraArgs.length>0&&(config.extraArgs=configuredExtraArgs);let configuredRunEnv=collectRunEnv(cfg,!1);if(Object.keys(configuredRunEnv).length>0){let existingEnv=config.env&&typeof config.env=="object"?config.env:{};config.env={...configuredRunEnv,...existingEnv}}return config}})),context.subscriptions.push(vscode8.commands.registerCommand("dmrun.openStudio",()=>handleOpenStudio()),vscode8.commands.registerCommand("dmrun.openWebClient",()=>handleOpenWebClient()),vscode8.commands.registerCommand("dmrun.setWorldPort",()=>handleSetPort("serverAdminUrl","http://127.0.0.1:8380",t("port.worldTitle"))),vscode8.commands.registerCommand("dmrun.setStudioPort",()=>handleSetPort("studioUrl","http://127.0.0.1:8400",t("port.studioTitle"))),vscode8.commands.registerCommand("dmrun.downloadRuntime",()=>handleDownloadRuntime()),vscode8.commands.registerCommand("dmrun.hotReload",()=>handleHotReload()),vscode8.commands.registerCommand("dmrun.runWorld",()=>handleRunWorld()),vscode8.commands.registerCommand("dmrun.debugWorld",()=>handleDebugWorld()),vscode8.commands.registerCommand("dmrun.selectDme",()=>handleSelectDme()),vscode8.commands.registerCommand("dmrun.openSettings",()=>vscode8.commands.executeCommand("workbench.action.openSettings","dmrun.")),vscode8.commands.registerCommand("dmrun.controlCenter.refresh",()=>{controlCenterProvider?.refresh()}),vscode8.commands.registerCommand("dmrun.restartLsp",()=>restartLanguageServer(!0)),vscode8.commands.registerCommand("dmrun.gotoLocation",async loc=>{loc&&typeof loc=="object"&&"uri"in loc&&"range"in loc&&await openLspLocation(loc)}),vscode8.commands.registerCommand("dmrun.peekImplementations",async(uriStr,line,col)=>{if(!activeClient?.isRunning||typeof uriStr!="string")return;let lineNum=Number(line)||0,colNum=Number(col)||0,vsLocs=(await activeClient.implementation(uriStr,lineNum,colNum)).map(toVsCodeLocation);vsLocs.length===1?await vscode8.window.showTextDocument(vsLocs[0].uri,{selection:vsLocs[0].range,preview:!1}):vsLocs.length>1&&await vscode8.commands.executeCommand("editor.action.showReferences",vscode8.Uri.parse(uriStr),new vscode8.Position(lineNum,colNum),vsLocs)}),vscode8.commands.registerCommand("dmrun.objectTree.refresh",()=>{objectTreeProvider?.refresh()}),vscode8.commands.registerCommand("dmrun.objectTree.toggleBuiltins",()=>{if(!objectTreeProvider)return;let shown=objectTreeProvider.toggleBuiltins();vscode8.window.showInformationMessage(t("tree.builtinsMsg",{state:t(shown?"tree.shown":"tree.hidden")}))}),vscode8.commands.registerCommand("dmrun.objectTree.toggleInherited",()=>{if(!objectTreeProvider)return;let shown=objectTreeProvider.toggleInherited();vscode8.window.showInformationMessage(t("tree.inheritedMsg",{state:t(shown?"tree.shown":"tree.hidden")}))}),vscode8.commands.registerCommand("dmrun.objectTree.filter",async()=>{if(!objectTreeProvider)return;let val=await vscode8.window.showInputBox({title:t("tree.filterTitle"),prompt:t("tree.filterPrompt"),value:objectTreeProvider.currentFilter});val!==void 0&&objectTreeProvider.setFilter(val)}),vscode8.commands.registerCommand("dmrun.objectTree.openIcon",async node=>{let iconPath=node?.dto?.iconInfo?.path;iconPath&&fs5.existsSync(iconPath)&&await vscode8.commands.executeCommand("vscode.openWith",vscode8.Uri.file(iconPath),DmiEditorProvider.viewType)}),vscode8.commands.registerCommand("dmrun.objectTree.revealCurrent",async()=>{let editor=vscode8.window.activeTextEditor;if(!editor||!activeClient?.isRunning||!objectTreeProvider)return;let info=await activeClient.typeAtPosition(editor.document.uri.toString(),editor.selection.active.line);info?.typePath?objectTreeProvider.setFilter(info.typePath):vscode8.window.showInformationMessage(t("tree.notInType"))}),vscode8.commands.registerCommand("dmrun.assets.refresh",()=>{assetsTreeProvider?.refresh()}),vscode8.commands.registerCommand("dmrun.assets.filter",async()=>{if(!assetsTreeProvider)return;let val=await vscode8.window.showInputBox({title:t("tree.assetsFilterTitle"),prompt:t("tree.assetsFilterPrompt"),value:assetsTreeProvider.currentFilter});val!==void 0&&assetsTreeProvider.setFilter(val)}),vscode8.commands.registerCommand("dmrun.createDmi",folderUri=>handleCreateDmi(folderUri)),vscode8.commands.registerCommand("dmrun.previewDmm",uriArg=>handlePreviewDmm(uriArg)),vscode8.commands.registerCommand("dmrun.showCallGraph",()=>handleShowCallGraph()),vscode8.commands.registerCommand("dmrun.findDmmPlacements",typePathArg=>handleFindDmmPlacements(typePathArg)),vscode8.commands.registerCommand("dmrun.unitTests.refresh",()=>{unitTestController?.refresh()}),vscode8.commands.registerCommand("dmrun.downloadToolchain",()=>handleDownloadToolchain())),await startLanguageServer(!1)}async function deactivate(){if(activeClient){let client=activeClient;activeClient=null,await client.stop()}}async function startLanguageServer(interactive){let cfg=getConfig(),lspPath=resolveBinary(cfg.get("lspPath",""),"dmrun-lsp");if(!lspPath){updateStatusBar("stopped",t("lsp.notFoundShort"));let msg=t("lsp.notFound");if(log(`[lsp] ${msg}`),interactive){let downloadBtn=t("toolchain.downloadBtn"),locateBtn=t("toolchain.selectBtn"),pick=await vscode8.window.showWarningMessage(msg,downloadBtn,locateBtn);pick===downloadBtn?await handleDownloadToolchain():pick===locateBtn&&await handleLocateLspBinary()}return}let roots=getWorkspaceRoots(),primaryRoot=roots[0],configuredDme=expandPathVars(cfg.get("dmePath",""),primaryRoot),effectiveDme=configuredDme||resolvePrimaryDme(roots),autoDetectDefines=cfg.get("autoDetectDefines",!0),configuredDefines=resolveEffectiveDefines(effectiveDme,cfg.get("defines",[])??[],autoDetectDefines).effective,reparseMode=cfg.get("reparseMode","onType")??"onType",validateIconStates=cfg.get("validateIconStates",!0),engineSourcePeek=cfg.get("engineSourcePeek","hoverAndGoto")??"hoverAndGoto",engineSourcePath=expandPathVars(cfg.get("engineSourcePath",""),primaryRoot),locale=getActiveLocale(),traceLevel=cfg.get("trace.server","off")??"off",workspaceFolders=(vscode8.workspace.workspaceFolders??[]).map(f=>({uri:f.uri.toString(),name:f.name})),client=new DmrunLspClient({command:lspPath,workspaceRoot:primaryRoot,workspaceFolders,dmePath:configuredDme||void 0,defines:configuredDefines,reparseMode,validateIconStates,engineSourcePeek,engineSourcePath:engineSourcePath||void 0,locale,traceLevel,onLog:line=>log(line),onDiagnostics:params=>{applyDiagnostics(params),scheduleEditorDecorationRefresh(120)},onStateChange:(state,detail)=>{updateStatusBar(state,detail),controlCenterProvider?.refresh(),state==="running"&&(objectTreeProvider?.refresh(),assetsTreeProvider?.refresh(),unitTestController?.refresh(),scheduleEditorDecorationRefresh(50))}});activeClient=client;try{await client.start();for(let doc of vscode8.workspace.textDocuments)isDmDocument(doc)&&client.didOpen(doc.uri.toString(),doc.languageId,doc.version,doc.getText());scheduleEditorDecorationRefresh(50),interactive&&vscode8.window.showInformationMessage(t("lsp.started",{name:client.info?.name??"dmrun-lsp",version:client.info?.version??""}).trim())}catch(err){let msg=err instanceof Error?err.message:String(err);log(`[lsp] failed to start: ${msg}`),updateStatusBar("error",msg),interactive&&vscode8.window.showErrorMessage(t("lsp.startFailed",{error:msg}))}}async function restartLanguageServer(interactive){if(diagnosticsCollection?.clear(),activeClient){let prev=activeClient;activeClient=null,await prev.stop()}await startLanguageServer(interactive)}async function handleOpenStudio(){let studioUrl=normalizeBaseUrl(getConfig().get("studioUrl","http://127.0.0.1:8400"));if(await probeUrl(studioUrl,1200)){await vscode8.env.openExternal(vscode8.Uri.parse(studioUrl));return}let launchBtn=t("studio.launchBtn"),openAnywayBtn=t("studio.openAnywayBtn"),choice=await vscode8.window.showInformationMessage(t("studio.notResponding",{url:studioUrl}),launchBtn,openAnywayBtn);if(choice===openAnywayBtn){await vscode8.env.openExternal(vscode8.Uri.parse(studioUrl));return}if(choice===launchBtn){let dmrunBin=await ensureDmrunBinary();if(!dmrunBin)return;let parsed=safeParseUrl(studioUrl),args=parsed?.port?["studio","--http",parsed.port]:["studio"],bundledWeb=path8.join(path8.dirname(dmrunBin),"web");fs5.existsSync(path8.join(bundledWeb,"index.html"))&&args.push("--web",bundledWeb);let term=getOrCreateTerminal("DMRun Studio",getWorkspaceRoots()[0]);term.show(!1),term.sendText(formatTerminalCommand(dmrunBin,args,process.platform,vscode8.env?.shell),!0),waitForServerAndOpenBrowser(studioUrl,"DMRun Studio","external")}}async function handleHotReload(explicitFsPath){let cfg=getConfig(),baseUrl=normalizeBaseUrl(cfg.get("serverAdminUrl","http://127.0.0.1:8380")),token=(cfg.get("adminToken","")??"").trim(),editor=vscode8.window.activeTextEditor,relTarget=null;if(explicitFsPath)relTarget=computeGameRelativePath(explicitFsPath);else if(editor&&editor.document.uri.scheme==="file"){let fsPath=editor.document.fileName;editor.document.isDirty&&await editor.document.save(),relTarget=computeGameRelativePath(fsPath)}let headers={};token&&(headers.Authorization=`Bearer ${token}`);let endpoint=`${baseUrl}/admin/reload`;log(`[hot-reload] POST ${endpoint}${relTarget?` (path=${relTarget})`:" (full scan)"}`);try{let resp=await httpRequest("POST",endpoint,relTarget?JSON.stringify({paths:[relTarget]}):void 0,headers,15e3),report=tryParseJson(resp.body);if(relTarget&&report&&Array.isArray(report.errors)&&report.errors.some(e=>e.includes("invalid game-relative path")||e.includes("untracked reload path"))&&(log("[hot-reload] targeted path not tracked by server; retrying with full scan"),resp=await httpRequest("POST",endpoint,void 0,headers,15e3),report=tryParseJson(resp.body)),resp.statusCode===403){vscode8.window.showErrorMessage(t("reload.forbidden"));return}if(resp.statusCode===404){vscode8.window.showWarningMessage(t("reload.unavailable"));return}if(!report){vscode8.window.showErrorMessage(t("reload.httpFailed",{status:resp.statusCode,body:resp.body.slice(0,200)}));return}let ms=typeof report.reload_ms=="number"?`${report.reload_ms.toFixed(1)} ms`:"n/a",procs=report.procs_reloaded??0,assets=report.assets_reloaded??0,errors=report.errors??[],warnings=report.warnings??[],needsReboot=report.needs_reboot??[];log(`[hot-reload] ok=${!!report.ok} procs=${procs} assets=${assets} latency=${ms}`),report.recompiled_procs?.length&&log(`[hot-reload] recompiled procs: ${report.recompiled_procs.join(", ")}`);for(let w of warnings)log(`[hot-reload warn] ${w}`);for(let nr of needsReboot)log(`[hot-reload reboot-needed] ${nr}`);for(let e of errors)log(`[hot-reload error] ${e}`);if(report.ok===!1||errors.length>0){outputChannel?.show(!0),vscode8.window.showErrorMessage(t("reload.failed",{ms,error:errors[0]??report.error??"DMRun"}));return}let parts=[t("reload.procs",{count:procs})];assets>0&&parts.push(t("reload.assets",{count:assets})),report.skin_reloaded&&parts.push(t("reload.skin"));let suffix=needsReboot.length>0?t("reload.rebootSuffix",{count:needsReboot.length}):"";vscode8.window.showInformationMessage(t("reload.success",{summary:parts.join(", "),ms,suffix}))}catch(err){let msg=err instanceof Error?err.message:String(err);log(`[hot-reload] request error: ${msg}`),vscode8.window.showErrorMessage(t("reload.unreachable",{endpoint,error:msg}))}}async function handleRunWorld(){let targetDme=await pickTargetDme(t("run.pickDme"));if(!targetDme)return;let dmrunBin=await ensureDmrunBinary();if(!dmrunBin)return;let extraArgs=["run",targetDme,"--lenient","--hot-reload"],cfg=getConfig(),definesInfo=resolveEffectiveDefines(targetDme,cfg.get("defines",[])??[],cfg.get("autoDetectDefines",!0));for(let def of definesInfo.effective)extraArgs.push("-D",def);let worldUrl=normalizeBaseUrl(cfg.get("serverAdminUrl","http://127.0.0.1:8380")),adminUrl=safeParseUrl(worldUrl);adminUrl?.port&&extraArgs.push("--http",adminUrl.port);let userExtraArgs=cfg.get("extraRunArgs",[])??[];for(let arg of userExtraArgs)typeof arg=="string"&&arg.trim()&&extraArgs.push(arg);let runEnv=collectRunEnv(cfg,!0),term=getOrCreateTerminal("DMRun Server",path8.dirname(targetDme));term.show(!1);let cmdLine=formatTerminalCommandWithEnv(dmrunBin,extraArgs,runEnv,process.platform,vscode8.env?.shell);term.sendText(cmdLine,!0);let browserTarget=getWebClientTarget();browserTarget!=="off"&&waitForServerAndOpenBrowser(worldUrl,path8.basename(targetDme),browserTarget)}function getWebClientTarget(){let raw=getConfig().get("webClientTarget","external");return raw==="simpleBrowser"||raw==="off"||raw==="external"?raw:"external"}async function handleOpenWebClient(){let worldUrl=normalizeBaseUrl(getConfig().get("serverAdminUrl","http://127.0.0.1:8380")),target=getWebClientTarget()==="simpleBrowser"?"simpleBrowser":"external";if(await probeUrl(worldUrl,1e3)){await openUrlInBrowser(worldUrl,target);return}let launchBtn=t("webClient.launchBtn"),openAnywayBtn=t("webClient.openAnywayBtn"),choice=await vscode8.window.showInformationMessage(t("webClient.notResponding",{url:worldUrl}),launchBtn,openAnywayBtn);choice===launchBtn?await handleRunWorld():choice===openAnywayBtn&&await openUrlInBrowser(worldUrl,target)}async function openUrlInBrowser(url,target){if(target==="simpleBrowser")try{await vscode8.commands.executeCommand("simpleBrowser.show",url);return}catch{}await vscode8.env.openExternal(vscode8.Uri.parse(url))}async function waitForServerAndOpenBrowser(url,label,target){let poll=async token=>{let deadline=Date.now()+9e4;for(;Date.now()<deadline;){if(token?.isCancellationRequested)return!1;if(await probeUrl(url,800))return!0;await new Promise(resolve2=>setTimeout(resolve2,500))}return!1};(typeof vscode8.window.withProgress=="function"?await vscode8.window.withProgress({location:vscode8.ProgressLocation?.Notification??15,title:t("webClient.waiting",{label,url}),cancellable:!0},(_progress,token)=>poll(token)):await poll())&&await openUrlInBrowser(url,target)}async function handleSetPort(settingKey,defaultUrl,title){let cfg=getConfig(),currentUrl=normalizeBaseUrl(cfg.get(settingKey,defaultUrl)),initialValue=safeParseUrl(currentUrl)?.port||currentUrl,raw=await vscode8.window.showInputBox({title,prompt:t("port.prompt",{current:currentUrl}),value:initialValue});if(raw===void 0)return;let nextUrl=parsePortOrUrlInput(raw,currentUrl);if(!nextUrl){vscode8.window.showErrorMessage(t("port.invalid"));return}if(typeof cfg.update=="function"){let hasWorkspace=(vscode8.workspace.workspaceFolders?.length??0)>0;await cfg.update(settingKey,nextUrl,hasWorkspace?vscode8.ConfigurationTarget?.Workspace??!1:vscode8.ConfigurationTarget?.Global??!0)}updateStatusBar(lastLspState,lastLspDetail),controlCenterProvider?.refresh(),vscode8.window.showInformationMessage(t("port.updated",{url:nextUrl}))}async function ensureDmrunBinary(){let existing=resolveBinary(getConfig().get("binPath",""),"dmrun");if(existing)return existing;let downloadBtn=t("runtime.downloadBtn"),locateBtn=t("toolchain.selectBtn"),pick=await vscode8.window.showWarningMessage(t("bin.notFound"),downloadBtn,locateBtn);return pick===downloadBtn?await handleDownloadRuntime():pick===locateBtn?await handleLocateDmrunBinary():null}async function handleDownloadRuntime(){let target=getVscodePlatformTarget();if(!target)return vscode8.window.showWarningMessage(t("runtime.unsupported",{platform:`${process.platform}-${process.arch}`})),null;let storageDir=activeGlobalStoragePath??path8.join(os2.homedir(),".dmrun","vscode-toolchain"),repo=getConfig().get("toolchainRepo","sernseek/dmrun")||"sernseek/dmrun",runDownload=async report=>downloadRuntimeFromGithub({storageDir,repo,onProgress:m=>{log(`[runtime] ${m}`),report?.(m)}});try{let res=typeof vscode8.window.withProgress=="function"?await vscode8.window.withProgress({location:vscode8.ProgressLocation?.Notification??15,title:t("runtime.downloading",{platform:target}),cancellable:!1},progress=>runDownload(message=>progress.report({message}))):await runDownload();return log(`[runtime] installed ${res.binPath} (${res.tag})`),controlCenterProvider?.refresh(),vscode8.window.showInformationMessage(t("runtime.downloaded",{file:res.binPath})),res.binPath}catch(err){let msg=err instanceof Error?err.message:String(err);return log(`[runtime] download failed: ${msg}`),vscode8.window.showErrorMessage(t("runtime.downloadFailed",{error:msg})),null}}async function handleLocateDmrunBinary(){let filters=process.platform==="win32"?{Executable:["exe"]}:void 0,selected=(await vscode8.window.showOpenDialog({canSelectMany:!1,filters,openLabel:"dmrun"}))?.[0]?.fsPath;if(!selected)return null;let cfg=getConfig();return typeof cfg.update=="function"&&await cfg.update("binPath",selected,vscode8.ConfigurationTarget?.Global??!0),controlCenterProvider?.refresh(),selected}async function handleDebugWorld(){let targetDme=await pickTargetDme(t("run.pickDme"));if(!targetDme)return;let cfg=getConfig(),definesInfo=resolveEffectiveDefines(targetDme,cfg.get("defines",[])??[],cfg.get("autoDetectDefines",!0)),folder=vscode8.workspace.workspaceFolders?.[0],adminUrl=safeParseUrl(cfg.get("serverAdminUrl","http://127.0.0.1:8380")),httpPort=adminUrl?.port&&Number(adminUrl.port)||8380;typeof vscode8.debug.startDebugging=="function"&&await vscode8.debug.startDebugging(folder,{type:"dmrun",request:"launch",name:`DMRun: Debug ${path8.basename(targetDme)}`,program:targetDme,defines:definesInfo.effective,lenient:!0,headless:!1,httpPort,stopOnEntry:!1})}async function handleSelectDme(){let roots=getWorkspaceRoots(),dmes=discoverWorkspaceDmes(roots);if(dmes.length===0){vscode8.window.showWarningMessage(t("run.noDme"));return}let picked=await vscode8.window.showQuickPick(dmes.map(p=>({label:path8.basename(p),description:path8.dirname(p),detail:p})),{placeHolder:t("dme.selectPlaceholder")});if(!picked?.detail)return;let cfg=getConfig();if(typeof cfg.update=="function"){let rel=roots[0]?path8.relative(roots[0],picked.detail):picked.detail,value=rel&&!rel.startsWith("..")&&!path8.isAbsolute(rel)?`\${workspaceFolder}/${rel.split(path8.sep).join("/")}`:picked.detail;await cfg.update("dmePath",value,vscode8.ConfigurationTarget?.Workspace??!1)}controlCenterProvider?.refresh(),await restartLanguageServer(!0)}async function pickTargetDme(placeHolder){let roots=getWorkspaceRoots(),configured=expandPathVars(getConfig().get("dmePath",""),roots[0]);if(configured&&fs5.existsSync(configured))return configured;let dmes=discoverWorkspaceDmes(roots);if(dmes.length===0){vscode8.window.showWarningMessage(t("run.noDme"));return}return dmes.length===1?dmes[0]:(await vscode8.window.showQuickPick(dmes.map(p=>({label:path8.basename(p),description:path8.dirname(p),detail:p})),{placeHolder}))?.detail}function resolvePrimaryDme(roots){let configured=expandPathVars(getConfig().get("dmePath",""),roots[0]);return configured&&fs5.existsSync(configured)?configured:discoverWorkspaceDmes(roots)[0]}function buildControlCenterSnapshot(){let cfg=getConfig(),roots=getWorkspaceRoots(),allDmes=discoverWorkspaceDmes(roots),primaryDme=resolvePrimaryDme(roots),defines=resolveEffectiveDefines(primaryDme,cfg.get("defines",[])??[],cfg.get("autoDetectDefines",!0)),lspFound=!!resolveBinary(cfg.get("lspPath",""),"dmrun-lsp"),dmrunFound=!!resolveBinary(cfg.get("binPath",""),"dmrun");return{primaryDme,allDmes,defines,lspState:lastLspState,lspDetail:lastLspDetail,lspFound,dmrunFound,studioUrl:normalizeBaseUrl(cfg.get("studioUrl","http://127.0.0.1:8400")),serverAdminUrl:normalizeBaseUrl(cfg.get("serverAdminUrl","http://127.0.0.1:8380")),webClientTarget:getWebClientTarget()}}async function handleCreateDmi(folderUri){if(!atelierBridge)return;let baseDir=getWorkspaceRoots()[0]??os2.homedir();if(folderUri&&typeof folderUri=="object"&&"fsPath"in folderUri){let p=String(folderUri.fsPath);fs5.existsSync(p)&&(baseDir=fs5.statSync(p).isDirectory()?p:path8.dirname(p))}let dest=await vscode8.window.showSaveDialog({defaultUri:vscode8.Uri.file(path8.join(baseDir,"new_icon.dmi")),filters:{"BYOND DMI":["dmi"]},saveLabel:t("dmi.createLabel")});if(!dest)return;let customLabel=t("dmi.dimCustomLabel"),dimPick=await vscode8.window.showQuickPick([{label:"32\xD732",description:t("dmi.dim32Desc")},{label:"64\xD764",description:t("dmi.dim64Desc")},{label:"16\xD716",description:t("dmi.dim16Desc")},{label:"48\xD748",description:t("dmi.dim48Desc")},{label:customLabel,description:t("dmi.dimCustomDesc")}],{placeHolder:t("dmi.pickDims")});if(!dimPick)return;let width=32,height=32;if(dimPick.label===customLabel){let raw=await vscode8.window.showInputBox({title:t("dmi.dimCustomTitle"),prompt:t("dmi.dimCustomPrompt"),value:"32x32"});if(!raw)return;let m=/^(\d+)\s*[x×,]\s*(\d+)$/i.exec(raw.trim());if(!m){vscode8.window.showErrorMessage(t("dmi.dimInvalid"));return}width=Math.max(1,Math.min(512,Number(m[1]))),height=Math.max(1,Math.min(512,Number(m[2])))}else{let[w,h]=dimPick.label.split("\xD7").map(Number);width=w||32,height=h||32}let initialState=await vscode8.window.showInputBox({title:t("dmi.stateTitle"),prompt:t("dmi.statePrompt"),value:"idle"})??"idle",dirsPick=await vscode8.window.showQuickPick([{label:"1",description:t("dmi.dir1Desc")},{label:"4",description:t("dmi.dir4Desc")},{label:"8",description:t("dmi.dir8Desc")}],{placeHolder:t("dmi.pickDirs")}),dirs=Number(dirsPick?.label??"1")||1;try{await atelierBridge.createDmi(dest.fsPath,{width,height,initial_state:initialState,dirs,frames:1}),assetsTreeProvider?.refresh(),await vscode8.commands.executeCommand("vscode.openWith",dest,DmiEditorProvider.viewType)}catch(err){vscode8.window.showErrorMessage(t("dmi.createFailed",{error:err instanceof Error?err.message:String(err)}))}}function createDmmPreviewHost(bridge){return{bridge,getLspClient:()=>activeClient,readRegion:async(filePath,x,y,z,width=1,height=1)=>{if(!activeClient?.isRunning)throw new Error("dmrun-lsp is not running");return await activeClient.dmmRegion(filePath,x,y,z,width,height)},saveTileEdits:async(filePath,sha256,edits,pruneUnusedKeys=!0)=>{if(!activeClient?.isRunning)throw new Error("dmrun-lsp is not running");return await activeClient.dmmSave(filePath,sha256,edits,pruneUnusedKeys)},onHotReload:async()=>{await handleHotReload()},onGotoTypePath:async typePath=>{if(!activeClient?.isRunning)return;let syms=await activeClient.workspaceSymbol(typePath),exact=syms.find(s=>s.name===typePath)??syms[0];exact?.location?await openLspLocation(exact.location):vscode8.window.showInformationMessage(t("dmm.noDef",{path:typePath}))},onOpenDmiFile:async(assetRoot,relIconPath)=>{let fullPath=path8.isAbsolute(relIconPath)?relIconPath:path8.join(assetRoot,relIconPath);fs5.existsSync(fullPath)&&await vscode8.commands.executeCommand("vscode.openWith",vscode8.Uri.file(fullPath),DmiEditorProvider.viewType)}}}async function handleShowCallGraph(){if(!activeClient?.isRunning){vscode8.window.showWarningMessage(t("lsp.notFound"));return}let editor=vscode8.window.activeTextEditor;if(!editor||!isDmDocument(editor.document)){vscode8.window.showInformationMessage("DMRun: Open a .dm file and place the cursor on a proc to view its Call & Signal Graph.");return}let uri=editor.document.uri.toString(),line=editor.selection.active.line,character=editor.selection.active.character,roots=getWorkspaceRoots(),primaryDme=resolvePrimaryDme(roots),baseDir=primaryDme?path8.dirname(primaryDme):roots[0]??path8.dirname(editor.document.fileName);await openCallGraphPanel(async depth=>{if(!activeClient?.isRunning)return null;let graph=await activeClient.callGraph(uri,line,character,depth);return graph&&graph.nodes&&graph.nodes.length>0?graph:null},async(file,line1,col1)=>{let absPath=path8.isAbsolute(file)?file:path8.join(baseDir,file),targetUri=vscode8.Uri.file(absPath),ln0=Math.max(0,(line1||1)-1),col0=Math.max(0,(col1||1)-1),pos=new vscode8.Position(ln0,col0);await vscode8.window.showTextDocument(targetUri,{selection:new vscode8.Range(pos,pos),preview:!1})})}async function handleFindDmmPlacements(typePathArg){if(!activeClient?.isRunning||!atelierBridge){vscode8.window.showWarningMessage(t("lsp.notFound"));return}let typePath=typeof typePathArg=="string"?typePathArg.trim():"";if(!typePath){let editor=vscode8.window.activeTextEditor;if(editor&&isDmDocument(editor.document)){let info=await activeClient.typeAtPosition(editor.document.uri.toString(),editor.selection.active.line);info?.typePath&&(typePath=info.typePath)}}if(!typePath){let entered=await vscode8.window.showInputBox({title:"Find in .dmm Maps",prompt:"Enter a DM atom type path (e.g. /obj/machinery/power/apc)",value:"/obj/"});if(!entered?.trim())return;typePath=entered.trim()}let res=typeof vscode8.window.withProgress=="function"?await vscode8.window.withProgress({location:vscode8.ProgressLocation?.Notification??15,title:`Scanning .dmm maps for ${typePath}...`,cancellable:!1},()=>activeClient.findDmmPlacements(typePath,!0,200)):await activeClient.findDmmPlacements(typePath,!0,200);if(!res||res.placements.length===0){vscode8.window.showInformationMessage(`DMRun: No .dmm map placements found for ${typePath}.`);return}let chosen=res.placements[0];if(res.placements.length>1){let picked=await vscode8.window.showQuickPick(res.placements.map(p=>({label:`$(map) ${p.map_path}`,description:`(${p.x}, ${p.y}, z=${p.z}) \u2014 ${p.count_in_map} in map`,detail:p.exact_path,placement:p})),{placeHolder:`${res.total_placements} placement(s) across ${res.total_maps_matched} map(s) for ${res.type_path}${res.truncated?" (showing first 200)":""}`});if(!picked)return;chosen=picked.placement}await openDmmPreviewPanel(vscode8.Uri.file(chosen.abs_path),createDmmPreviewHost(atelierBridge),{focusTarget:{x:chosen.x,y:chosen.y,z:chosen.z,label:chosen.exact_path}})}async function handlePreviewDmm(uriArg){if(!atelierBridge)return;let targetUri;uriArg&&typeof uriArg=="object"&&"fsPath"in uriArg?targetUri=uriArg:vscode8.window.activeTextEditor?.document.fileName.toLowerCase().endsWith(".dmm")?targetUri=vscode8.window.activeTextEditor.document.uri:targetUri=(await vscode8.window.showOpenDialog({canSelectMany:!1,filters:{"BYOND DMM":["dmm"]},openLabel:t("dmm.openLabel")}))?.[0],targetUri&&await openDmmPreviewPanel(targetUri,createDmmPreviewHost(atelierBridge))}async function handleDownloadToolchain(){let target=getVscodePlatformTarget();if(!target){vscode8.window.showWarningMessage(t("toolchain.unsupported",{platform:`${process.platform}-${process.arch}`}));return}let storageDir=activeGlobalStoragePath??path8.join(os2.homedir(),".dmrun","vscode-toolchain"),repo=getConfig().get("toolchainRepo","sernseek/dmrun")||"sernseek/dmrun",runDownload=async report=>downloadToolchainFromGithub({storageDir,repo,onProgress:m=>{log(`[toolchain] ${m}`),report?.(m)}});try{let res=typeof vscode8.window.withProgress=="function"?await vscode8.window.withProgress({location:vscode8.ProgressLocation?.Notification??15,title:t("toolchain.downloading",{platform:target}),cancellable:!1},progress=>runDownload(message=>progress.report({message}))):await runDownload();log(`[toolchain] installed ${res.files.join(", ")} (${res.tag})`),vscode8.window.showInformationMessage(t("toolchain.downloaded",{dir:res.binDir})),await restartLanguageServer(!0)}catch(err){let msg=err instanceof Error?err.message:String(err);log(`[toolchain] download failed: ${msg}`),vscode8.window.showErrorMessage(t("toolchain.downloadFailed",{error:msg}))}}async function handleLocateLspBinary(){let filters=process.platform==="win32"?{Executable:["exe"]}:void 0,selected=(await vscode8.window.showOpenDialog({canSelectMany:!1,filters,openLabel:"dmrun-lsp"}))?.[0]?.fsPath;if(!selected)return;let cfg=getConfig();typeof cfg.update=="function"&&await cfg.update("lspPath",selected,vscode8.ConfigurationTarget?.Global??!0),await restartLanguageServer(!0)}function applyDiagnostics(params){if(!diagnosticsCollection)return;let uri=vscode8.Uri.parse(params.uri),converted=params.diagnostics.map(toVsCodeDiagnostic);diagnosticsCollection.set(uri,converted)}function toVsCodeRange(range){return new vscode8.Range(new vscode8.Position(Math.max(0,range.start.line),Math.max(0,range.start.character)),new vscode8.Position(Math.max(0,range.end.line),Math.max(0,range.end.character)))}function toVsCodeLocation(loc){return new vscode8.Location(vscode8.Uri.parse(loc.uri),toVsCodeRange(loc.range))}function toVsCodeDiagnostic(d){let severity=typeof d.severity=="number"&&d.severity>=1&&d.severity<=4?d.severity-1:vscode8.DiagnosticSeverity.Error,diag=new vscode8.Diagnostic(toVsCodeRange(d.range),d.message,severity);return diag.source=d.source??"dmrun-lang",d.code!==void 0&&(diag.code=d.code),Array.isArray(d.relatedInformation)&&d.relatedInformation.length>0&&(diag.relatedInformation=d.relatedInformation.map(ri=>new vscode8.DiagnosticRelatedInformation(toVsCodeLocation(ri.location),ri.message))),diag}function toVsCodeCompletionItem(item){let kind=typeof item.kind=="number"&&item.kind>=1?item.kind-1:void 0,ci=new vscode8.CompletionItem(item.label,kind);return item.detail&&(ci.detail=item.detail),item.documentation&&(ci.documentation=typeof item.documentation=="string"?item.documentation:new vscode8.MarkdownString(item.documentation.value)),item.insertText&&(ci.insertText=item.insertText),item.sortText&&(ci.sortText=item.sortText),item.filterText&&(ci.filterText=item.filterText),ci}function toVsCodeSymbolKind(lspKind){return Math.max(0,lspKind-1)}function toVsCodeDocumentSymbol(sym){let range=toVsCodeRange(sym.range),selRange=toVsCodeRange(sym.selectionRange);(selRange.start.line<range.start.line||selRange.end.line>range.end.line||selRange.start.line===range.start.line&&selRange.start.character<range.start.character||selRange.end.line===range.end.line&&selRange.end.character>range.end.character)&&(selRange=range);let out=new vscode8.DocumentSymbol(sym.name,sym.detail??"",toVsCodeSymbolKind(sym.kind),range,selRange);return Array.isArray(sym.children)&&sym.children.length>0&&(out.children=sym.children.map(toVsCodeDocumentSymbol)),out}function computePreprocessorInlayHints(document,range){let hints=[],stack=[],maxLine=Math.min(document.lineCount-1,range.end.line);for(let lineNum=0;lineNum<=maxLine;lineNum++){let text=document.lineAt(lineNum).text,trimmed=text.trim(),ifMatch=/^#\s*(ifdef|ifndef|if)\s+(.+)$/.exec(trimmed);if(ifMatch){let directive=ifMatch[1],cond=ifMatch[2].replace(/\/\/.*$/,"").trim();stack.push(directive==="ifndef"?`!${cond}`:cond);continue}if(/^#\s*endif\b/.test(trimmed)){let cond=stack.pop();if(cond&&lineNum>=range.start.line&&!trimmed.includes("//")){let hint=new vscode8.InlayHint(new vscode8.Position(lineNum,text.length),` // ${cond}`,vscode8.InlayHintKind.Type);hint.paddingLeft=!0,hints.push(hint)}}}return hints}function getConfig(){return vscode8.workspace.getConfiguration("dmrun")}function getWorkspaceRoots(){return(vscode8.workspace.workspaceFolders??[]).map(f=>f.uri.fsPath)}function isDmDocument(doc){return doc.uri.scheme!=="file"?!1:doc.languageId==="dm"?!0:DM_EXTENSIONS.has(path8.extname(doc.fileName).toLowerCase())}function expandPathVars(raw,workspaceRoot){return expandUserPath(raw,workspaceRoot)}function resolveBinary(configuredPath,binName){return resolveBinaryCrossPlatform({configuredPath,binName,workspaceRoots:getWorkspaceRoots(),extensionPath:activeExtensionPath,globalStoragePath:activeGlobalStoragePath})}function discoverWorkspaceDmes(roots){let found=[],seen=new Set,addIfDme=dir=>{try{for(let entry of fs5.readdirSync(dir,{withFileTypes:!0}))if(entry.isFile()&&entry.name.toLowerCase().endsWith(".dme")){let full=path8.join(dir,entry.name);seen.has(full)||(seen.add(full),found.push(full))}}catch{}};for(let root of roots){addIfDme(root);let helloDir=path8.join(root,"examples","hello");found.length===0&&fs5.existsSync(helloDir)&&addIfDme(helloDir)}return found.sort((a,b)=>{let aTg=path8.basename(a).toLowerCase()==="tgstation.dme"?0:1,bTg=path8.basename(b).toLowerCase()==="tgstation.dme"?0:1;return aTg-bTg||a.localeCompare(b)}),found}function computeGameRelativePath(filePath){let dir=path8.dirname(filePath);for(let depth=0;depth<6;depth++){try{if(fs5.readdirSync(dir).some(name=>name.toLowerCase().endsWith(".dme"))){let rel=path8.relative(dir,filePath).split(path8.sep).join("/");if(rel&&!rel.startsWith(".."))return rel;break}}catch{break}let parent=path8.dirname(dir);if(parent===dir)break;dir=parent}for(let root of getWorkspaceRoots()){let rel=path8.relative(root,filePath).split(path8.sep).join("/");if(rel&&!rel.startsWith("..")&&!path8.isAbsolute(rel))return rel}return null}function updateStatusBar(state,detail){if(lastLspState=state,lastLspDetail=detail??"",!statusBarItem)return;let studioUrl=normalizeBaseUrl(getConfig().get("studioUrl","http://127.0.0.1:8400")),adminUrl=normalizeBaseUrl(getConfig().get("serverAdminUrl","http://127.0.0.1:8380")),icon=state==="running"?"$(rocket)":state==="starting"?"$(sync~spin)":state==="error"?"$(warning)":"$(rocket)";statusBarItem.text=`${icon} ${t("status.title")}`;let lspSummary=detail?`${state} (${detail})`:state;statusBarItem.tooltip=t("status.tooltip",{studioUrl,lspSummary,adminUrl})}function collectRunEnv(cfg,includeJitDefaults){let env4={};if(includeJitDefaults){let jitMode=cfg.get("jit","on");jitMode==="on"?env4.DMRUN_JIT="1":jitMode==="off"&&(env4.DMRUN_JIT="0");let jitThreshold=cfg.get("jitThreshold",64);typeof jitThreshold=="number"&&Number.isInteger(jitThreshold)&&jitThreshold>=1&&jitThreshold!==64&&(env4.DMRUN_JIT_THRESHOLD=String(jitThreshold))}let rawEnv=cfg.get("runEnv",{});if(rawEnv&&typeof rawEnv=="object")for(let[k,v]of Object.entries(rawEnv))(typeof v=="string"||typeof v=="number"||typeof v=="boolean")&&(env4[k]=String(v));return env4}function getOrCreateTerminal(name,cwd){let existing=vscode8.window.terminals.find(t2=>t2.name===name);return existing||vscode8.window.createTerminal({name,cwd})}function normalizeBaseUrl(url){return url.trim().replace(/\/+$/,"")||"http://127.0.0.1:8400"}function safeParseUrl(raw){try{return new URL(raw)}catch{return null}}function tryParseJson(raw){try{return JSON.parse(raw)}catch{return null}}async function probeUrl(baseUrl,timeoutMs){try{let res=await httpRequest("GET",`${baseUrl}/`,void 0,{},timeoutMs);return res.statusCode>0&&res.statusCode<500}catch{return!1}}function httpRequest(method,rawUrl,body,extraHeaders={},timeoutMs=1e4){return new Promise((resolve2,reject)=>{let parsed=new URL(rawUrl),transport=parsed.protocol==="https:"?https3:http2,headers={...extraHeaders},bodyBuf;body!==void 0&&(bodyBuf=Buffer.from(body,"utf8"),headers["Content-Type"]="application/json; charset=utf-8",headers["Content-Length"]=bodyBuf.length);let req=transport.request({protocol:parsed.protocol,hostname:parsed.hostname,port:parsed.port||(parsed.protocol==="https:"?443:80),path:`${parsed.pathname}${parsed.search}`,method,headers,timeout:timeoutMs},res=>{let chunks=[];res.on("data",chunk=>chunks.push(chunk)),res.on("end",()=>{resolve2({statusCode:res.statusCode??0,body:Buffer.concat(chunks).toString("utf8")})})});req.on("timeout",()=>{req.destroy(new Error(`HTTP request timed out after ${timeoutMs}ms`))}),req.on("error",reject),bodyBuf&&req.write(bodyBuf),req.end()})}function log(message){outputChannel?.appendLine(message)}function logError(contextName,err){let msg=err instanceof Error?err.message:String(err);log(`[lsp ${contextName} error] ${msg}`)}0&&(module.exports={activate,deactivate,resolveBinary});
//# sourceMappingURL=extension.js.map
