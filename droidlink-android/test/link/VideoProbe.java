package link;

import java.io.*;
import java.nio.*;
import java.util.Arrays;
import java.util.function.LongSupplier;
import static link.Wire.*;

/** Exercise the encoder-to-wire path without an Android runtime or a device. */
public final class VideoProbe {
    static final class Clock implements LongSupplier {
        long now;
        public long getAsLong(){return now;}
    }

    private static byte[] bytes(int... values){
        byte[] b=new byte[values.length];
        for(int i=0;i<b.length;i++)b[i]=(byte)values[i];
        return b;
    }

    private static byte[] join(byte[]... parts){
        ByteArrayOutputStream result=new ByteArrayOutputStream();
        for(byte[] part:parts)result.writeBytes(part);
        return result.toByteArray();
    }

    private static ByteBuffer window(byte[] body){
        ByteBuffer b=ByteBuffer.allocateDirect(body.length+8);
        b.putInt(0xdeadbeef).put(body).putInt(0xfeedface);
        b.position(4).limit(4+body.length);
        return b.asReadOnlyBuffer().order(ByteOrder.LITTLE_ENDIAN).mark();
    }

    private static void intact(ByteBuffer b,byte[] body) throws Exception {
        check(b.position()==4 && b.limit()==4+body.length &&
                b.order()==ByteOrder.LITTLE_ENDIAN,"source buffer window altered");
        b.reset();
        check(b.position()==4 && b.equals(ByteBuffer.wrap(body)),"source buffer content or mark altered");
    }

    private static void buffer(VideoOutput output,byte[] body,int flags,int seq) throws Exception {
        ByteBuffer data=window(body);
        output.buffer(data,4,body.length,flags,200+seq,300+seq);
        intact(data,body);
    }

    // Also consumed via stdout by offline cross-language tests. Syntax-only
    // NALs distinguish parameter generations, IDRs and dependent pictures.
    private static void replay(OutputStream stream,boolean hevc) throws Exception {
        Clock clock=new Clock();
        VideoOutput video=new VideoOutput(new Wire(null,stream),17,1,clock,hevc);
        byte[] vps=bytes(0,0,0,3,0x40,1,0x10);
        byte[] sps=hevc?bytes(0,0,0,3,0x42,1,0x11):bytes(0,0,0,1,0x67,0x11);
        byte[] pps=hevc?bytes(0,0,0,3,0x44,1,0x12):bytes(0,0,0,1,0x68,0x12);
        byte[] config=hevc?join(vps,sps,pps):join(sps,pps);
        if(hevc)video.format(300,window(config),null,null);
        else video.format(300,window(sps),window(pps),null);
        buffer(video,hevc?config:sps,2,1);
        buffer(video,hevc?bytes(0,0,0,3,0x26,1,0x31):bytes(0,0,0,1,0x65,0x31),1,2);
        buffer(video,hevc?bytes(0,0,0,3,2,1,0x32):bytes(0,0,0,1,0x61,0x32),0,3);
        pps[pps.length-1]=0x22;
        if(hevc)video.format(304,window(vps),window(sps),window(pps));
        else video.format(304,window(sps),window(pps),null);
        buffer(video,hevc?bytes(0,0,0,3,0x28,1,0x33):bytes(0,0,0,1,0x65,0x33),1,5);
        clock.now=1000;
        check(!video.running(),"finite replay did not expire");
        video.end();
    }

    private static final class Reader {
        final DataInputStream in;
        int seq;
        Reader(ByteArrayOutputStream wire){
            in=new DataInputStream(new ByteArrayInputStream(wire.toByteArray()));
        }
        void frame(int kind,int flags,long us,byte[] expected) throws Exception {
            check(in.readInt()==0x444c4e4b && in.readUnsignedByte()==1 &&
                    in.readUnsignedByte()==kind && in.readUnsignedShort()==flags &&
                    in.readInt()==17 && in.readInt()==seq,"bad DLNK header at seq "+seq);
            long pts=in.readLong();
            check((kind==STAMP || pts==us) && in.readInt()==expected.length &&
                    Arrays.equals(in.readNBytes(expected.length),expected),"bad frame at seq "+seq);
        }
        void pair(int flags,long pts,long encoded,byte[] data) throws Exception {
            frame(STAMP,0,0,ByteBuffer.allocate(8).putLong(encoded).array());
            frame(VIDEO,flags,pts,data);
            seq++;
        }
        void done() throws Exception {check(in.read()==-1,"extra wire data");}
    }

    private static void verifyReplay(boolean hevc) throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        replay(stream,hevc);
        Reader r=new Reader(stream);
        byte[] sets=hevc?bytes(0,0,0,3,64,1,16,0,0,0,3,66,1,17,0,0,0,3,68,1,18)
                :bytes(0,0,0,1,103,17,0,0,0,1,104,18);
        r.pair(2,0,300,sets);
        r.pair(2,201,301,hevc?sets:Arrays.copyOf(sets,6));
        r.pair(1,202,302,hevc?bytes(0,0,0,3,38,1,49):bytes(0,0,0,1,101,49));
        r.pair(0,203,303,hevc?bytes(0,0,0,3,2,1,50):bytes(0,0,0,1,97,50));
        sets[sets.length-1]=34;
        r.pair(2,0,304,sets);
        r.pair(1,205,305,hevc?bytes(0,0,0,3,40,1,51):bytes(0,0,0,1,101,51));
        r.frame(END,0,0,new byte[0]);
        r.done();
    }

    @FunctionalInterface
    interface Action {void run() throws Exception;}
    private static void rejects(Action action) throws Exception {
        try {action.run();throw new AssertionError("expected rejection");}
        catch(IOException expected){}
    }

    private static void formatAndBounds() throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        VideoOutput video=new VideoOutput(new Wire(null,stream),17,0,new Clock(),false);
        byte[] sps=bytes(0,0,1,0x67,1),pps=bytes(0,0,0,1,0x68,2),idr=bytes(0,0,1,0x65,3);
        ByteBuffer s=window(sps),p=window(pps);
        video.format(300,s,p,null);
        intact(s,sps);
        intact(p,pps);
        buffer(video,idr,1,1); // Only the output format provided configuration.
        video.format(302,window(bytes(0,0,1,0x67,4)),null,null);
        video.format(303,null,window(pps)); // A partial event must not replay old keys.
        video.format(304,null,ByteBuffer.allocate(0),null);
        video.buffer(null,0,0,0,0,0);
        buffer(video,sps,2,4);
        buffer(video,pps,2,5);
        buffer(video,join(sps,pps,idr),7,6);
        byte[] mixed=bytes(0,0,0,2,0x68,2,0,0,0,2,0x68,3);
        ByteBuffer mixedView=window(mixed);
        video.format(307,s,mixedView);
        intact(mixedView,mixed);
        intact(s,sps);

        rejects(()->video.format(308,ByteBuffer.allocate(VideoOutput.CSD_LIMIT+1)));
        rejects(()->video.format(308,s,ByteBuffer.allocate(VideoOutput.CSD_LIMIT)));
        rejects(()->video.format(308,s,window(bytes(0,0,0,7,0x68,1))));
        rejects(()->video.format(308,window(bytes(1,2,3,4,5))));
        rejects(()->video.buffer(s,3,sps.length,1,0,0));
        rejects(()->video.buffer(s,4,sps.length+1,1,0,0));
        rejects(()->video.buffer(s,Integer.MAX_VALUE,sps.length,1,0,0));
        rejects(()->video.buffer(s,4,-1,1,0,0));
        rejects(()->video.buffer(s,4,MAX+1,1,0,0));
        rejects(()->video.buffer(null,0,2,1,0,0));
        buffer(video,idr,1,8); // No failed send may consume a sequence number.
        byte[] maxCsd=new byte[VideoOutput.CSD_LIMIT];
        ByteBuffer.wrap(maxCsd).putInt(maxCsd.length-4).put((byte)0x67);
        maxCsd[maxCsd.length-1]=9;
        video.format(309,ByteBuffer.wrap(maxCsd));
        Reader r=new Reader(stream);
        r.pair(2,0,300,join(sps,pps));
        r.pair(1,201,301,idr);
        r.pair(2,0,302,bytes(0,0,1,0x67,4));
        r.pair(2,0,303,pps);
        r.pair(2,204,304,sps);
        r.pair(2,205,305,pps);
        r.pair(3,206,306,join(sps,pps,idr));
        r.pair(2,0,307,join(sps,pps,bytes(0,0,0,1,0x68,3)));
        r.pair(1,208,308,idr);
        r.pair(2,0,309,maxCsd);
        r.done();
    }

    // 00 00 01 67 can mean a three-byte start plus an AVC SPS or
    // a four-byte length of 359. Exercise the tie and both neighbours.
    private static void formatTies(boolean hevc) throws Exception {
        int header=hevc?0x42:0x67,collision=4+256+header;
        byte[] pps=hevc?bytes(0,0,0,1,0x44,1,9):bytes(0,0,0,1,0x68,9);
        for(int profile:hevc?new int[]{1}:new int[]{0x64,0x42}){
            for(int n=collision-1;n<=collision+1;n++){
                byte[] entry=new byte[n];
                Arrays.fill(entry,(byte)profile);
                ByteBuffer.wrap(entry).putInt(256+header);
                checkMixed(hevc,entry,pps,entry);
            }
        }
        // A genuine length followed by the parameter header is still
        // converted for a mixed event. Do not insert a spurious header.
        byte[] prefixed=new byte[collision];
        Arrays.fill(prefixed,(byte)(hevc?1:0x64));
        ByteBuffer.wrap(prefixed).putInt(collision-4).put((byte)header);
        checkMixed(hevc,prefixed,pps,join(bytes(0,0,0,1),Arrays.copyOfRange(prefixed,4,collision)));
    }

    private static void checkMixed(boolean hevc,byte[] sps,byte[] pps,byte[] expected) throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        VideoOutput video=new VideoOutput(new Wire(null,stream),17,0,new Clock(),hevc);
        ByteBuffer part=window(sps);
        video.format(900,part,window(pps));
        intact(part,sps);
        Reader r=new Reader(stream);
        r.pair(2,0,900,join(expected,pps));
        r.done();
    }

    private static void timers() throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        Wire wire=new Wire(null,stream);
        Clock clock=new Clock();
        for(int seconds:new int[]{Integer.MIN_VALUE,-1,601,Integer.MAX_VALUE})
            rejects(()->new VideoOutput(wire,17,seconds,clock,false));
        for(int seconds:new int[]{1,5,600}){
            clock.now=5_000_000_000L;
            VideoOutput video=new VideoOutput(wire,17,seconds,clock,false);
            check(video.running(),"stream ended at start");
            clock.now+=seconds*1000L-1;
            check(video.running(),"stream ended early");
            clock.now++;
            check(!video.running(),"stream missed deadline");
        }
        clock.now=0;
        VideoOutput video=new VideoOutput(wire,17,0,clock,false);
        clock.now=999;
        video.heartbeat();
        check(stream.size()==0,"early heartbeat");
        clock.now++;
        video.heartbeat();
        clock.now=1200;
        byte[] idr=bytes(0,0,1,0x65,1);
        buffer(video,idr,1,0);
        clock.now=2199;
        video.heartbeat();
        clock.now++;
        video.heartbeat();
        clock.now=31_536_000_000L;
        check(video.running(),"continuous stream expired");
        video.heartbeat();
        rejects(video::end);
        Reader r=new Reader(stream);
        r.frame(PONG,0,0,new byte[0]);
        r.pair(1,200,300,idr);
        r.frame(PONG,0,0,new byte[0]);
        r.frame(PONG,0,0,new byte[0]);
        r.done();

        // With no active display, a failed heartbeat must escape to cleanup.
        Wire closed=new Wire(null,new OutputStream(){
            public void write(int b) throws IOException {throw new IOException("peer closed");}
        });
        VideoOutput idle=new VideoOutput(closed,17,0,clock,false);
        rejects(idle::heartbeat);
        rejects(()->buffer(new VideoOutput(closed,17,0,clock,false),idr,1,0));
    }

    public static void main(String[] args) throws Exception {
        if(args.length!=0){
            check(args.length==1 && (args[0].equals("avc") || args[0].equals("hevc")),"codec");
            replay(System.out,args[0].equals("hevc"));
            return;
        }
        verifyReplay(false);
        verifyReplay(true);
        formatAndBounds();
        formatTies(false);
        formatTies(true);
        System.out.println("JVM AVC/HEVC SPS framing ties and genuine lengths PASS");
        System.out.println("JVM AVC/HEVC format CSD + buffer fallback + wire ordering + bounds PASS");
        timers();
        System.out.println("JVM timed/continuous stream + heartbeat + disconnect propagation PASS");
    }
}
