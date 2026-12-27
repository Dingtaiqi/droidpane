// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.IOException;
import java.nio.Buffer;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.ShortBuffer;
import static link.Wire.*;

/** The first audio sample and video presentation timestamps use CLOCK_MONOTONIC. */
final class PcmOutput {
    static final int RATE=48000,CHANNELS=2,FRAMES=480;
    private static final long PERIOD_US=FRAMES*1000000L/RATE;
    private final Wire wire;
    private final byte[] bytes=new byte[FRAMES*CHANNELS*2];
    private final ShortBuffer encoded=ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN).asShortBuffer();
    private long frames,lastUs;

    PcmOutput(Wire wire){this.wire=wire;}

    // AudioRecord timestamps describe a position in the hardware pipeline,
    // which may be ahead of the caller's read cursor. Some devices omit
    // timestamps or expose a clock in the wrong timebase. Fall back to the
    // monotonic read time less one packet and bridge batched HAL deliveries
    // using the exact number of samples sent.
    private long timestamp(long nowUs,long position,long hardwareNs){
        long stamp=nowUs-PERIOD_US;
        if(hardwareNs>0 && position>=0 && position>=frames-RATE && position<=frames+RATE){
            long estimate=hardwareNs/1000+(frames-position)*1000000/RATE;
            if(estimate<=nowUs && estimate>=nowUs-250000)stamp=estimate;
        }
        if(frames==0)return Math.max(1,stamp);
        long expected=lastUs+PERIOD_US;
        long error=stamp-expected;
        // Preserve real long discontinuities. Smooth sub-buffer jitter rather
        // than presenting rapid bursts as separate clock-rate changes.
        if(error<=30000)stamp=expected+Math.max(-200,Math.min(200,error/16));
        return Math.max(lastUs+1,Math.min(nowUs,stamp));
    }

    void packet(short[] samples,long nowUs,long position,long hardwareNs) throws IOException {
        check(samples.length==CHANNELS*FRAMES,"invalid PCM sample count");
        if(frames==0){
            byte[] format=ByteBuffer.allocate(16).putInt(RATE).putInt(CHANNELS).putInt(16).putInt(FRAMES).array();
            wire.send(AUDIO_CONFIG,0,0,0,0,format,format.length);
        }
        ((Buffer)encoded).rewind();
        encoded.put(samples);
        long pts=timestamp(nowUs,position,hardwareNs);
        wire.send(PCM,0,0,(int)(frames/FRAMES),pts,bytes,bytes.length);
        frames+=FRAMES;
        lastUs=pts;
    }
}
