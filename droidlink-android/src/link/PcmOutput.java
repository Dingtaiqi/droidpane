// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.IOException;
import java.nio.Buffer;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.ShortBuffer;
import java.util.Arrays;
import static link.Wire.*;

/** The first audio sample and video presentation timestamps use CLOCK_MONOTONIC. */
final class PcmOutput {
    static final int RATE=48000,CHANNELS=2,FRAMES=480;
    static final int SAMPLES=FRAMES*CHANNELS,MAX_PACKETS=4;
    private static final long PERIOD_US=FRAMES*1000000L/RATE;
    private final Wire wire;
    private final boolean adaptive,lab;
    private final byte[] bytes=new byte[SAMPLES*2];
    private final ShortBuffer encoded=ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer();
    private final short[] pending;
    private int used;
    private long frames,lastUs,lastHardwareNs,lastPosition;
    private final Stamp stamp=new Stamp();

    PcmOutput(Wire wire){this(wire,false,false);}
    PcmOutput(Wire wire,boolean adaptive,boolean lab){
        this.wire=wire;this.adaptive=adaptive;this.lab=lab;
        pending=new short[SAMPLES*(adaptive?MAX_PACKETS:1)];
    }

    static final class Stamp { long nowUs,position,hardwareNs; }
    interface Source {
        int read(short[] dst,int offset,int length,boolean blocking);
        void time(Stamp out);
    }

    // Only the first packet can block. Never discard a partial trailing
    // packet or wait to fill an artificial batch on a low-jitter source.
    int drain(Source source) throws IOException {
        while(used<SAMPLES)read(source,SAMPLES-used,true);
        for(int i=1;adaptive && i<MAX_PACKETS && used<pending.length;i++){
            if(read(source,pending.length-used,false)==0)break;
        }
        source.time(stamp);
        int packets=used/SAMPLES;
        for(int i=0;i<packets;i++){
            int offset=i*SAMPLES;
            emit(pending,offset,(used-offset)/CHANNELS,stamp.nowUs,stamp.position,
                    stamp.hardwareNs,i+1==packets);
        }
        used-=packets*SAMPLES;
        if(used>0)System.arraycopy(pending,packets*SAMPLES,pending,0,used);
        return packets;
    }
    private int read(Source source,int length,boolean blocking) throws IOException {
        int n=source.read(pending,used,length,blocking);
        check(n>=0 && n<=length && n%CHANNELS==0 && (!blocking || n>0),"audio read failed");
        if(lab)Arrays.fill(pending,used,used+n,(short)0);
        used+=n;
        return n;
    }

    private long timestamp(long nowUs,long position,long hardwareNs,int queued){
        // Anchor at the first unread sample, including any partial tail that
        // was drained from the same HAL burst. Reject stale/wrong-timebase
        // hardware pairs without poisoning the next valid observation.
        long stamp=nowUs-queued*1000000L/RATE;
        if(hardwareNs>0 && position>=0 && position>=frames-RATE && position<=frames+RATE &&
                (!adaptive || position>=lastPosition && hardwareNs>=lastHardwareNs)){
            long estimate=hardwareNs/1000+(frames-position)*1000000/RATE;
            if(estimate<=nowUs && estimate>=nowUs-250000){
                stamp=estimate;
                lastHardwareNs=hardwareNs;
                lastPosition=position;
            }
        }
        if(frames==0)return Math.max(1,stamp);
        long expected=lastUs+PERIOD_US;
        long error=stamp-expected;
        if(error<=30000){
            long step=adaptive?40:200;
            stamp=expected+Math.max(-step,Math.min(step,error/(adaptive?32:16)));
        }
        return Math.max(lastUs+1,Math.min(nowUs,stamp));
    }

    void packet(short[] samples,long nowUs,long position,long hardwareNs) throws IOException {
        check(samples.length==SAMPLES,"invalid PCM sample count");
        emit(samples,0,FRAMES,nowUs,position,hardwareNs,true);
    }
    private void emit(short[] samples,int offset,int queued,long nowUs,long position,long hardwareNs,
                      boolean last) throws IOException {
        if(frames==0){
            byte[] format=ByteBuffer.allocate(16).putInt(RATE).putInt(CHANNELS).putInt(16).putInt(FRAMES).array();
            wire.send(AUDIO_CONFIG,0,0,0,0,format,format.length);
        }
        // Lab payload storage is zero-initialized and never populated with
        // samples. This also protects callers using the single-packet path.
        if(!lab){
            ((Buffer)encoded).rewind();
            encoded.put(samples,offset,SAMPLES);
        }
        long pts=timestamp(nowUs,position,hardwareNs,queued);
        wire.pcm((int)(frames/FRAMES),pts,bytes,last);
        frames+=FRAMES;
        lastUs=pts;
    }
}
