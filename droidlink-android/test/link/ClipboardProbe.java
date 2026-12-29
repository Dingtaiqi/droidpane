// SPDX-License-Identifier: MIT OR Apache-2.0
package link;

import java.io.*;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import static link.Wire.*;

final class ClipboardProbe {
    static final class Memory implements ClipboardSync.Port {
        long version=100;
        int writes,reads,polls;
        boolean closed;
        String current="not sent";
        public long stamp(){return version;}
        public String read(){reads++;return current;}
        public void write(String s){writes++;current=s;version++;}
        public void polled(){
            if(++polls==2){current="local\n设备 😀 ";version++;}
            if(polls==3)version++;
        }
        public void close(){closed=true;}
    }

    static void interop(Wire w) throws Exception {
        w.read().expect(CLIP_OPEN,0,0);
        Memory port=new Memory();
        ClipboardSync.serve(w,port);
        check(port.closed && port.writes==1 && port.polls==4,"clipboard session leaked");
    }

    private static byte[] exercise(Memory p,byte[] data) throws IOException {
        ByteArrayOutputStream reply=new ByteArrayOutputStream();
        ClipboardSync.serve(new Wire(new ByteArrayInputStream(data),reply),p);
        return reply.toByteArray();
    }
    private static void reject(int type,int seq,long generation,byte[] b) throws IOException {
        ByteArrayOutputStream packets=new ByteArrayOutputStream();
        new Wire(null,packets).send(type,0,0,seq,generation,b,b.length);
        Memory port=new Memory();
        try {
            exercise(port,packets.toByteArray());
            throw new AssertionError("unexpected clipboard operation");
        }catch(IOException expected){
            check(port.closed && port.writes==0,"clipboard side effect on rejection");
            check(!expected.getMessage().contains("secret"),"clipboard text leaked");
        }
    }
    private static void reply(DataInputStream in,int type,int seq,long rev,String text) throws Exception {
        check(in.readInt()==0x444c4e4b && in.read()==1 && in.read()==type && in.readUnsignedShort()==0 &&
              in.readInt()==0 && in.readInt()==seq && in.readLong()==rev,"reply header mismatch");
        byte[] data=new byte[in.readInt()];
        in.readFully(data);
        check(Arrays.equals(data,text.getBytes(StandardCharsets.UTF_8)),"reply bytes mismatch");
    }
    public static void main(String[] args) throws Exception {
        byte[] empty={};
        reject(CLIP_POLL,2,1,empty);
        reject(CLIP_READ,1,2,empty);
        reject(CLIP_WRITE,1,1,new byte[]{(byte)0xc3,0x28});
        reject(CLIP_WRITE,1,1,"secret\0".getBytes(StandardCharsets.UTF_8));
        reject(CLIP_WRITE,1,1,new byte[CHUNK+1]);
        reject(COPY,1,1,empty);
        String limit="😀".repeat(CHUNK/4);
        check(ClipboardSync.encode(limit).length==CHUNK,"UTF-8 limit");
        try {ClipboardSync.encode(limit+" ");throw new AssertionError("oversize text");}
        catch(IOException expected){}
        ByteArrayOutputStream input=new ByteArrayOutputStream();
        Wire w=new Wire(null,input);
        byte[] value="first".getBytes(StandardCharsets.UTF_8);
        w.send(CLIP_POLL,0,0,1,1,empty,0);
        w.send(CLIP_WRITE,0,0,2,1,value,value.length);
        w.send(CLIP_WRITE,0,0,3,2,value,value.length);
        w.send(CLIP_POLL,0,0,4,2,empty,0);
        w.send(CLIP_POLL,0,0,5,2,empty,0);
        w.send(CLIP_POLL,0,0,6,3,empty,0);
        w.send(CLIP_READ,0,0,7,4,empty,0);
        w.empty(END,0,0);
        Memory port=new Memory();
        DataInputStream in=new DataInputStream(new ByteArrayInputStream(exercise(port,input.toByteArray())));
        reply(in,ACK,0,1,"");reply(in,ACK,1,1,"");reply(in,ACK,2,2,"");
        reply(in,ACK,3,2,"");reply(in,ACK,4,2,"");reply(in,CLIP_UPDATE,5,3,"local\n设备 😀 ");
        reply(in,ACK,6,4,"");reply(in,CLIP_UPDATE,7,4,"local\n设备 😀 ");reply(in,ACK,0,0,"");
        check(in.read()==-1 && port.writes==1 && port.closed,"duplicate, unread data or leak");
        String[] cell={null};
        CommandClipboard fallback=new CommandClipboard(argv->{
            switch(argv[0]){
                case "help":return "get-text\nset-text TEXT\n";
                case "get-text":return cell[0]==null?"\n":cell[0]+"\n";
                case "set-text":check(argv.length==2,"argument split");cell[0]=argv[1];return "";
                default:throw new AssertionError();
            }
        });
        long first=fallback.stamp();
        fallback.write(" \t'quoted' & $value\n测试😀\n");
        check(fallback.stamp()>first && fallback.read().endsWith("\n测试😀\n"),"command text changed");
        try {new CommandClipboard(a->"No shell command implementation.");throw new AssertionError("no fallback");}
        catch(IOException expected){}
        System.out.println("JVM clipboard revisions, UTF-8 byte bound, stale requests, no echo, command fallback PASS");
    }
}
