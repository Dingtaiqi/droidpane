package link;

import java.io.*;
import java.security.*;

final class Wire {
    static final int PING=1,PONG=2,ACK=3,ERROR=4,STREAM=5,VIDEO=6,END=7,TOUCH=8,
        PUSH=9,PULL=10,BLOCK=11,DIGEST=12,SET_CLIP=13,GET_CLIP=14,STAMP=15,DISPLAY=16,FILE_PUT=17,FILE_GET=18,PREFIX=19,PROCEED=20,LIVE_TOUCH=21,
        KEY=22,TEXT=23,COPY=24,CLIP_TEXT=25,REJECTED=26,SCROLL=27,PASTE=28,
        VIDEO_CONFIG=29,CANCEL_TOUCH=30,AUDIO=31,AUDIO_CONFIG=32,PCM=33,
        BITRATE=34,BITRATE_STATUS=35,SCREEN_POWER=36,
        PROFILE=37,PROFILE_STATUS=38,ADAPTIVE_AUDIO=39,LAB_AUDIO=40,
        CLIP_OPEN=41,CLIP_POLL=42,CLIP_READ=43,CLIP_WRITE=44,CLIP_UPDATE=45,CLIP_TRIAL=46,
        REQUEST_IDR=47,IDR_STATUS=48;
    static final int CHUNK=256*1024, MAX=8*1024*1024;
    final DataInputStream in;
    final DataOutputStream out;

    Wire(InputStream in, OutputStream out) {
        this.in=new DataInputStream(in);
        this.out=new DataOutputStream(new BufferedOutputStream(out,65536));
    }
    static void check(boolean ok,String message) throws IOException {
        if (!ok) throw new IOException(message);
    }

    static class Frame {
        final int type, display, seq;
        final long us;
        final byte[] data;
        Frame(int t,int d,int s,long u,byte[] b) {type=t;display=d;seq=s;us=u;data=b;}
        void expect(int t,int d,int s) throws IOException {
            check(type==t && display==d && seq==s,"unexpected frame");
        }
    }
    Frame read() throws IOException {
        check(in.readInt()==0x444c4e4b && in.readUnsignedByte()==1,"bad header");
        int t=in.readUnsignedByte();
        check(in.readUnsignedShort()==0,"unexpected flags");
        int d=in.readInt(),s=in.readInt();
        long u=in.readLong();
        int n=in.readInt();
        check(d>=0 && n>=0,"invalid frame");
        boolean valid;
        switch(t) {
            case PING: case ACK: case END: case GET_CLIP: case SET_CLIP: valid=n==0;break;
            case STREAM: valid=n==24;break;
            case FILE_PUT: case FILE_GET: valid=n>=10 && n<=4105;break;
            case REQUEST_IDR: case CLIP_OPEN: case CLIP_READ: case CLIP_POLL:
            case PROCEED: case LIVE_TOUCH: case COPY: case CANCEL_TOUCH: valid=n==0;break;
            case AUDIO: case ADAPTIVE_AUDIO: valid=n==0;break;
            case BITRATE: case LAB_AUDIO: valid=n==4;break;
            case CLIP_TRIAL: case PROFILE: valid=n==16;break;
            case SCREEN_POWER: valid=n==1;break;
            case KEY: valid=n==8;break;
            case CLIP_WRITE: case TEXT: case PASTE: valid=n>0 && n<=CHUNK;break;
            case SCROLL: valid=n==16;break;
            case TOUCH: valid=n>=13 && n<=94 && (n-4)%9==0;break;
            case PUSH: case PULL: valid=n>=1 && n<=4096;break;
            case BLOCK: valid=n>=1 && n<=CHUNK;break;
            case DIGEST: valid=n==32;break;
            default: valid=false;
        }
        check(valid,"unexpected opcode/length");
        byte[] b=new byte[n];in.readFully(b);
        return new Frame(t,d,s,u,b);
    }
    synchronized void send(int t,int flags,int d,int s,long u,byte[] b,int n) throws IOException {
        frame(t,flags,d,s,u,b,n);
        if (t!=BLOCK && t!=STAMP) out.flush();
    }
    // Several complete HAL packets may already be waiting. Flush the last
    // one in this batch immediately, without waiting for the next read.
    synchronized void pcm(int seq,long us,byte[] b,boolean last) throws IOException {
        frame(PCM,0,0,seq,us,b,b.length);
        if(last)out.flush();
    }
    private void frame(int t,int flags,int d,int s,long u,byte[] b,int n) throws IOException {
        check(n>=0 && n<=MAX,"oversize payload");
        out.writeInt(0x444c4e4b);out.writeByte(1);out.writeByte(t);out.writeShort(flags);
        out.writeInt(d);out.writeInt(s);out.writeLong(u);out.writeInt(n);
        out.write(b,0,n);
    }
    void empty(int t,int d,int seq) throws IOException {
        send(t,0,d,seq,0,new byte[0],0);
    }
    void receive(OutputStream dst,long limit) throws Exception {
        MessageDigest hash=MessageDigest.getInstance("SHA-256");
        long total=0;
        for(int seq=0;;seq++){
            Frame f=read();
            if(f.type==DIGEST){
                f.expect(DIGEST,0,seq);
                check(MessageDigest.isEqual(f.data,hash.digest()),"digest mismatch");
                dst.flush();return;
            }
            f.expect(BLOCK,0,seq);
            total+=f.data.length;check(total<=limit,"transfer too large");
            hash.update(f.data);dst.write(f.data);
        }
    }
    void transmit(InputStream src,long limit) throws Exception {
        MessageDigest hash=MessageDigest.getInstance("SHA-256");
        byte[] b=new byte[CHUNK];long total=0;int seq=0,n;
        while((n=src.read(b))!=-1) {
            total+=n;check(total<=limit,"transfer too large");
            hash.update(b,0,n);send(BLOCK,0,0,seq++,0,b,n);
        }
        send(DIGEST,0,0,seq,0,hash.digest(),32);
    }
}
