// node check/check.mjs <Minecraft libraries directory> <Netty version>
import { readdirSync, mkdtempSync } from "node:fs";
import { join, delimiter } from "node:path";
import { tmpdir } from "node:os";
import { execFileSync, spawn } from "node:child_process";
import { createServer } from "node:net";
import { once } from "node:events";
import assert from "node:assert/strict";
const root = join(process.argv[2], "io", "netty");
const version = process.argv[3];
const classes = mkdtempSync(join(tmpdir(), "game-proxy-"));
const cp = [classes, ...["netty-common","netty-buffer","netty-transport","netty-resolver"].map(m =>
  join(root,m,version,m+"-"+version+".jar"))].join(delimiter);
execFileSync("javac", ["-d", classes, "-cp", cp, "check/ProxySmoke.java"]);
const user="tester", password="a:b@c";
const auth = Buffer.from(user+":"+password).toString("base64");
for (const mode of ["http","socks5","system"]) {
  let passed=false;
  const listener=createServer(socket=>{
    let state = 0, buf = Buffer.alloc(0);
    socket.on("data", part=>{
      buf=Buffer.concat([buf,part]);
      if(state===3){
        assert.equal(buf[0],42);
        passed=true;
        socket.end(Buffer.from([43]));
        return;
      }
      if(mode==="http"){
        if(!buf.includes("\r\n\r\n")) return;
        assert.ok(buf.toString().startsWith("CONNECT 127.0.0.1:25565 HTTP/1.1\r\n"));
        assert.ok(buf.toString().includes("Proxy-Authorization: Basic "+auth+"\r\n"));
        socket.write("HTTP/1.1 200 OK\r\n\r\n"); state=3;
      }else if(state===0){
        if(buf.length<3)return;
        const method=mode==="system"?0:2;
        assert.deepEqual([...buf],[5,1,method]);
        socket.write(Buffer.from([5,method])); state=method===0?2:1;
      }else if(state===1){
        if(buf.length<3+user.length+password.length)return;
        assert.deepEqual(buf,Buffer.concat([Buffer.from([1,user.length]),Buffer.from(user),Buffer.from([password.length]),Buffer.from(password)]));
        socket.write(Buffer.from([1,0]));state=2;
      }else{
        if(buf.length<10)return;
        assert.deepEqual([...buf],[5,1,0,1,127,0,0,1,99,221]);
        socket.write(Buffer.from([5,0,0,1,127,0,0,1,0,1]));state=3;
      }
      buf=Buffer.alloc(0);
    });
  });
  listener.listen(0,"127.0.0.1");await once(listener,"listening");
  const port=String(listener.address().port);
  const system=mode==="system"?["-DsocksProxyHost=127.0.0.1","-DsocksProxyPort="+port,"-DsocksNonProxyHosts="]:[];
  const child=spawn("java",[...system,"-javaagent:target/scam-game-proxy.jar","-cp",cp,"ProxySmoke"],{stdio:["pipe","inherit","inherit"],timeout:12000});
  for(const value of [mode,"127.0.0.1",port,...(mode==="system"?["",""]:[user,password])]){
    const data=Buffer.from(value);child.stdin.write(Buffer.from([0,data.length]));child.stdin.write(data);
  }
  child.stdin.end();
  const [code]=await once(child,"exit");listener.close();
  assert.equal(code,0);assert.ok(passed);console.log(version,mode,"OK");
}
