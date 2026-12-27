// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.*;
import java.nio.*;
import java.util.Arrays;
import static link.Wire.*;
import static link.PcmOutput.*;

final class AudioProbe {
    interface Op {void run() throws Exception;}
    static void reject(Op op) throws Exception {
        try {op.run();throw new AssertionError("invalid request accepted");}
        catch(IOException | ReflectiveOperationException expected){}
    }
    static byte[] word(int value){return ByteBuffer.allocate(4).putInt(value).array();}
    public static final class Policy {
        public static final int RULE_MATCH_UID=123;
        int calls,owner;
        public void addMixRule(int code,Object uid){
            if(code!=RULE_MATCH_UID)throw new AssertionError("incorrect rule");
            calls++;owner=(Integer)uid;
        }
        public void addRule(Object attributes,int rule){throw new AssertionError("broadened rule");}
    }
    private static void commands() throws Exception {
        for(int i=0;i<2;i++){
            AudioMode a=AudioMode.parse(new Frame(LAB_AUDIO,0,0,0,word(i)),true);
            check(a.lab && a.adaptive==(i==1),"lab mode");
            a=AudioMode.parse(new Frame(i==1?ADAPTIVE_AUDIO:AUDIO,0,0,0,new byte[0]),false);
            check(!a.lab && a.adaptive==(i==1),"ordinary mode");
        }
        for(Frame f:new Frame[]{new Frame(LAB_AUDIO,1,0,0,word(1)),new Frame(LAB_AUDIO,0,1,0,word(1)),
                new Frame(LAB_AUDIO,0,0,1,word(1)),new Frame(LAB_AUDIO,0,0,0,word(2)),
                new Frame(LAB_AUDIO,0,0,0,new byte[0]),new Frame(AUDIO,0,0,0,new byte[0]),
                new Frame(ADAPTIVE_AUDIO,0,0,0,new byte[0])})reject(()->AudioMode.parse(f,true));
        reject(()->AudioMode.parse(new Frame(LAB_AUDIO,0,0,0,word(0)),false));
        Policy builder=new Policy();
        AudioMode.shellRule(Policy.class,builder,2000);
        check(builder.calls==1 && builder.owner==2000,"shell-only rule");
        reject(()->AudioMode.shellRule(Policy.class,builder,0));
        reject(()->AudioMode.shellRule(Object.class,builder,2000));
        reject(()->AudioMode.shellRule(Policy.class,new Object(),2000));
        check(builder.calls==1,"fallback after rejection");
    }
    private static final class Feed implements Source {
        int available,read,blocks,drains;
        long now=1_000_000;
        boolean hardware;
        public int read(short[] dst,int offset,int length,boolean blocking){
            if(blocking)blocks++;else drains++;
            int n=Math.min(available,length);
            for(int i=0;i<n;i++)dst[offset+i]=(short)(++read);
            available-=n;
            return n;
        }
        public void time(Stamp stamp){
            stamp.nowUs=now;
            stamp.position=read/CHANNELS;
            stamp.hardwareNs=hardware?now*1000:0;
        }
    }
    private static ByteBuffer packets(ByteArrayOutputStream out) throws IOException {
        ByteBuffer bytes=ByteBuffer.wrap(out.toByteArray());
        check(bytes.getInt()==0x444c4e4b && bytes.get()==1 && bytes.get()==AUDIO_CONFIG
                && bytes.getShort()==0 && bytes.getLong()==0 && bytes.getLong()==0
                && bytes.getInt()==16 && bytes.getInt()==RATE && bytes.getInt()==CHANNELS
                && bytes.getInt()==16 && bytes.getInt()==FRAMES,"PCM configuration");
        return bytes;
    }
    static long packet(ByteBuffer b,int seq,boolean lab) throws IOException {
        check(b.getInt()==0x444c4e4b && b.get()==1 && b.get()==PCM && b.getShort()==0
                && b.getInt()==0 && b.getInt()==seq,"PCM identity");
        long pts=b.getLong();
        check(b.getInt()==SAMPLES*2,"PCM bytes");
        b.order(ByteOrder.LITTLE_ENDIAN);
        for(int i=0;i<SAMPLES;i++)check(b.getShort()==(lab?0:(short)(seq*SAMPLES+i+1)),
                "PCM contents or lab disclosure");
        b.order(ByteOrder.BIG_ENDIAN);
        return pts;
    }
    static void batch(boolean hardware,boolean lab) throws Exception {
        Feed feed=new Feed();feed.hardware=hardware;
        ByteArrayOutputStream out=new ByteArrayOutputStream();
        PcmOutput pcm=new PcmOutput(new Wire(null,out),true,lab);
        feed.available=5*SAMPLES+SAMPLES/2;
        check(pcm.drain(feed)==4 && feed.blocks==1 && feed.available==SAMPLES+SAMPLES/2,
                "adaptive batch must be bounded");
        check(out.size()==44+4*(28+SAMPLES*2),"unflushed batch");
        feed.now+=15_000;
        check(pcm.drain(feed)==1 && feed.available==0,"partial tail");
        feed.available=SAMPLES/2;
        feed.now+=5_000;
        check(pcm.drain(feed)==1 && feed.available==0 && feed.blocks==3,"partial carry");
        ByteBuffer bytes=packets(out);
        for(int i=0;i<6;i++)check(packet(bytes,i,lab)==960_000+i*10_000L,"PCM batch clock");
        check(!bytes.hasRemaining(),"duplicate PCM");
        reject(()->pcm.drain(feed));
        feed.available=1;
        reject(()->pcm.drain(feed));
    }
    static void timing() throws Exception {
        Feed source=new Feed();
        ByteArrayOutputStream out=new ByteArrayOutputStream();
        PcmOutput pcm=new PcmOutput(new Wire(null,out),false,true);
        source.available=3*SAMPLES;
        check(pcm.drain(source)==1 && source.drains==0 && source.available==2*SAMPLES,"legacy read changed");
        check(packet(packets(out),0,true)==990_000,"legacy timestamp");
        out.reset();
        pcm=new PcmOutput(new Wire(null,out),true,true);
        short[] samples=new short[SAMPLES];Arrays.fill(samples,(short)7);
        pcm.packet(samples,1_020_000,960,1_020_000_000L);
        pcm.packet(samples,1_040_000,480,1_035_000_000L);
        pcm.packet(samples,1_045_000,Long.MAX_VALUE,Long.MAX_VALUE);
        pcm.packet(samples,1_400_000,0,0);
        ByteBuffer b=packets(out);
        check(packet(b,0,true)==1_000_000,"first hardware sample");
        check(packet(b,1,true)==1_010_040,"adaptive slew ceiling");
        check(packet(b,2,true)==1_020_080,"invalid position fallback");
        check(packet(b,3,true)==1_390_000,"discontinuity not preserved");
    }
    public static void main(String[] args) throws Exception {
        commands();
        for(boolean hardware:new boolean[]{false,true})for(boolean lab:new boolean[]{false,true})batch(hardware,lab);
        timing();
        System.out.println("JVM shell-only route, zero lab PCM, bounded drain, partial tail, sample clock and discontinuity PASS");
    }
}
