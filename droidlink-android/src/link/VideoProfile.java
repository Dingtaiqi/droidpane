// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.nio.ByteBuffer;

final class VideoProfile {
    final int width,height,fps,bps;
    VideoProfile(int width,int height,int fps,int bps){
        this.width=width;this.height=height;this.fps=fps;this.bps=bps;
    }
    static VideoProfile decode(byte[] bytes){
        ByteBuffer data=ByteBuffer.wrap(bytes);
        return new VideoProfile(data.getInt(),data.getInt(),data.getInt(),data.getInt());
    }
    boolean valid(){
        return width>=64 && width<=8192 && height>=64 && height<=8192 &&
                ((width|height)&1)==0 && fps>=1 && fps<=240 && bps>=64000 && bps<=200000000;
    }
    boolean within(VideoProfile original){
        return valid() && width<=original.width && height<=original.height &&
                fps<=original.fps && bps<=original.bps;
    }
}
