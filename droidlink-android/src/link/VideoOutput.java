package link;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.function.LongSupplier;
import static link.Wire.*;

/** One wire sequence and time budget across every display/encoder restart. */
final class VideoOutput {
    static final int CSD_LIMIT=1<<20;
    private static final int CONFIG=2;
    private final Wire wire;
    private final int display;
    private final boolean hevc;
    private final LongSupplier clock;
    private final long start,duration;
    private long lastMessage;
    private int seq;
    private final ByteBuffer stamp=ByteBuffer.allocate(8);
    private byte[] bytes=new byte[65536];

    VideoOutput(Wire wire,int display,int seconds,LongSupplier elapsedMillis,boolean hevc) throws IOException {
        check(seconds>=0 && seconds<=600,"invalid stream duration");
        this.wire=wire;
        this.display=display;
        this.hevc=hevc;
        clock=elapsedMillis;
        start=clock.getAsLong();
        duration=1000L*seconds;
    }

    boolean running(){
        return duration==0 || clock.getAsLong()-start<duration;
    }

    // This descriptor does not consume the sequence number of the next
    // STAMP + VIDEO pair. It is emitted after every successful restart.
    void configuration(Screens.Mode mode,int width,int height) throws IOException {
        ByteBuffer data=ByteBuffer.allocate(24);
        data.putInt(hevc?1:0).putInt(mode.width).putInt(mode.height)
            .putInt(mode.rotation).putInt(width).putInt(height);
        wire.send(VIDEO_CONFIG,0,display,seq,System.nanoTime()/1000,data.array(),24);
    }

    void heartbeat() throws IOException {
        long now=clock.getAsLong();
        if(now-lastMessage>=1000){
            wire.empty(PONG,display,seq);
            lastMessage=now;
        }
    }

    void end() throws IOException {
        check(duration!=0,"continuous stream cannot end on a timer");
        wire.empty(END,display,seq);
    }

    private boolean parameter(byte header){
        if(header<0)return false;
        int type=hevc?header>>1:header&31;
        return hevc?type>=32 && type<=34:type==7 || type==8;
    }

    // A four-byte NAL length can also start with 00 00 01. Only choose
    // lengths when they account for the whole CSD entry.
    private boolean lengths(ByteBuffer data){
        int p=data.position(),end=data.limit();
        while(p<end){
            if(end-p<4)return false;
            int n=data.getInt(p);
            if(n<2 || n>end-p-4)return false;
            // Even an exact length may consume the SPS header. Prefer
            // the start code if only it leads to a parameter set.
            if(p==data.position() && (n>>>8)==1 && parameter(data.get(p+3))
                    && !parameter(data.get(p+4)))return false;
            p+=4+n;
        }
        return true;
    }

    // Use only the readable windows from this single format change. Never
    // fill a missing key from a previous format or an earlier encoder.
    void format(long encodedUs,ByteBuffer... csd) throws IOException {
        int total=0;
        for(ByteBuffer part:csd){
            if(part==null)continue;
            check(part.remaining()<=CSD_LIMIT-total,"oversize format configuration");
            total+=part.remaining();
        }
        if(total==0)return;
        ByteBuffer data=ByteBuffer.allocate(total);
        boolean annex=false;
        boolean[] prefixed=new boolean[csd.length];
        for(int i=0;i<csd.length;i++){
            ByteBuffer part=csd[i];
            if(part==null || !part.hasRemaining())continue;
            ByteBuffer view=part.duplicate().order(ByteOrder.BIG_ENDIAN);
            prefixed[i]=lengths(view);
            if(!prefixed[i]){
                int p=view.position();
                while(p<view.limit() && view.get(p)==0)p++;
                check(p-view.position()>=2 && p<view.limit()-1 && view.get(p)==1,
                        "unsupported format configuration framing");
                annex=true;
            }
            data.put(view);
        }
        // Preserve all-length CSD so the host can resolve subsequent framing
        // ties. In a mixed format event, convert just the lengths to starts.
        if(annex){
            int offset=0;
            for(int i=0;i<csd.length;i++){
                if(csd[i]==null)continue;
                int end=offset+csd[i].remaining();
                if(prefixed[i]){
                    while(offset<end){
                        int size=data.getInt(offset);
                        data.putInt(offset,1);
                        offset+=4+size;
                    }
                }
                offset=end;
            }
        }
        send(CONFIG,0,encodedUs,data.array(),total);
    }

    // Keep the ordinary buffer path even when format CSD was present.
    // BUFFER_FLAG_CODEC_CONFIG may carry updated sets or an inline picture.
    void buffer(ByteBuffer source,int offset,int size,int flags,long ptsUs,long encodedUs) throws IOException {
        if(size==0)return;
        check(size>0 && size<=MAX,"video frame too large");
        check(source!=null && offset>=source.position() && offset<=source.limit()-size,
                "invalid video buffer range");
        if(bytes.length<size)bytes=new byte[size];
        ByteBuffer data=source.duplicate();
        // Use the Android boot class path's Buffer-returning descriptors.
        java.nio.Buffer bounds=data;
        bounds.limit(offset+size);
        bounds.position(offset);
        data.get(bytes,0,size);
        send(flags&3,ptsUs,encodedUs,bytes,size);
    }

    private void send(int flags,long ptsUs,long encodedUs,byte[] data,int size) throws IOException {
        stamp.putLong(0,encodedUs);
        // A timed PONG from the command thread may only appear between pairs.
        synchronized(wire){
            wire.send(STAMP,0,display,seq,System.nanoTime()/1000,stamp.array(),8);
            wire.send(VIDEO,flags,display,seq,ptsUs,data,size);
        }
        seq++;
        lastMessage=clock.getAsLong();
    }
}
