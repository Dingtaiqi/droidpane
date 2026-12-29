package link;

import android.hardware.display.*;
import android.media.*;
import android.os.SystemClock;
import android.view.Surface;
import java.nio.ByteBuffer;
import static link.Wire.*;

final class Capture {
    static void stream(Wire w,Frame request,String expectedLab) throws Exception {
        VideoProfile original=VideoProfile.decode(request.data);
        ByteBuffer b=ByteBuffer.wrap(request.data);
        int seconds=b.getInt(16),codec=b.getInt(20);
        check(original.valid() && (codec==0||codec==1),"invalid stream config");
        Capture c=new Capture(request.display,expectedLab,codec);
        c.reader=new Screens.Reader();
        c.screens=new Screens(request.display,original.width,original.height);
        c.video=new VideoOutput(w,request.display,seconds,SystemClock::elapsedRealtime,codec==1);
        try(VideoCommands control=new VideoCommands(w,request.display,original)){
            c.commands=control;
            control.start();
            c.poll(w);
            Screens.Mode initial=c.screens.source();
            Screens.pinLab(initial,expectedLab);
            if(initial!=null && initial.codecBars())c.lab=initial;
            while(c.video.running()){
                Screens.Mode mode=c.screens.source();
                if(mode==null){
                    control.apply(null);
                    SystemClock.sleep(250);
                    c.poll(w);
                    continue;
                }
                if(c.lab!=null){
                    check(c.lab.sameSource(mode),"lab source changed");
                    c.reader.requireCodecLab(request.display,c.lab.name);
                    LabChannel.verify(c.lab.name,request.display);
                } else check(!mode.codecBars(),"unexpected lab source");
                VideoProfile profile=control.desired();
                int[] size=mode.encoded(profile.width,profile.height);
                c.capture(w,size[0],size[1],profile.fps,control.bitrate());
            }
        }
        c.video.end();
    }

    private final int display,codec;
    private final String expectedLab;
    private Screens.Mode lab;
    private Screens.Reader reader;
    private Screens screens;
    private VideoOutput video;
    private VideoCommands commands;
    private long lastPoll;

    private Capture(int display,String expectedLab,int codec){
        this.display=display;this.expectedLab=expectedLab;this.codec=codec;
    }
    private boolean poll(Wire w) throws Exception {
        lastPoll=SystemClock.elapsedRealtime();
        video.heartbeat();
        return screens.update(w,expectedLab==null?reader.snapshot():reader.laboratory(display,expectedLab));
    }

    // Only this short-lived object is replaced by a rotation or live
    // profile. The socket, display identity and sequence clock stay intact.
    private final class Pipeline implements AutoCloseable {
        MediaCodec encoder;
        Surface surface;
        VirtualDisplay mirror;
        CodecBars bars;

        void prepare(int width,int height,int fps,int bps) throws Exception {
            String mime=codec==0?MediaFormat.MIMETYPE_VIDEO_AVC:MediaFormat.MIMETYPE_VIDEO_HEVC;
            MediaFormat fmt=MediaFormat.createVideoFormat(mime,width,height);
            fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT,MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
            fmt.setInteger(MediaFormat.KEY_FRAME_RATE,fps);
            fmt.setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER,fps);
            fmt.setInteger(MediaFormat.KEY_BIT_RATE,bps);
            fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL,1);
            fmt.setInteger(MediaFormat.KEY_MAX_B_FRAMES,0);
            if(lab==null)fmt.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER,2000000L/fps);
            fmt.setInteger(MediaFormat.KEY_COLOR_STANDARD,MediaFormat.COLOR_STANDARD_BT709);
            fmt.setInteger(MediaFormat.KEY_COLOR_TRANSFER,MediaFormat.COLOR_TRANSFER_SDR_VIDEO);
            fmt.setInteger(MediaFormat.KEY_COLOR_RANGE,MediaFormat.COLOR_RANGE_LIMITED);
            String name=null;
            for(MediaCodecInfo ci:new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()){
                if(!ci.isEncoder() || !ci.isHardwareAccelerated())continue;
                for(String type:ci.getSupportedTypes())if(type.equalsIgnoreCase(mime) &&
                        ci.getCapabilitiesForType(type).getVideoCapabilities()
                            .areSizeAndRateSupported(width,height,fps)){
                    name=ci.getName();break;
                }
                if(name!=null)break;
            }
            check(name!=null,"no matching hardware encoder");
            encoder=MediaCodec.createByCodecName(name);
            encoder.configure(fmt,null,null,MediaCodec.CONFIGURE_FLAG_ENCODE);
            surface=encoder.createInputSurface();
        }
        void start(int width,int height,int fps) throws Exception {
            if(lab==null){
                mirror=(VirtualDisplay)DisplayManager.class.getMethod("createVirtualDisplay",
                    String.class,int.class,int.class,int.class,Surface.class)
                    .invoke(null,"DroidLink",width,height,display,surface);
                check(mirror!=null,"mirror unavailable");
            } else bars=new CodecBars(surface,width,height,fps);
            encoder.start();
        }
        @Override public void close(){
            try {
                if(bars!=null)bars.close();
                if(mirror!=null)mirror.release();
            } finally {
                try {if(surface!=null)surface.release();}
                finally {if(encoder!=null)encoder.release();}
            }
        }
    }

    private void capture(Wire w,int width,int height,int fps,int bps) throws Exception {
        try(Pipeline pipe=new Pipeline()){
            if(!commands.prepare(()->pipe.prepare(width,height,fps,bps)))return;
            if(poll(w))return;
            if(!commands.prepare(()->pipe.start(width,height,fps)))return;
            if(poll(w))return;
            commands.started(screens,video,width,height);
            MediaCodec encoder=pipe.encoder;
            MediaCodec.BufferInfo info=new MediaCodec.BufferInfo();
            VideoCommands.Encoder rates=new VideoCommands.Encoder(){
                @Override public void bitrate(int requested){
                    android.os.Bundle parameters=new android.os.Bundle();
                    parameters.putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE,requested);
                    encoder.setParameters(parameters);
                }
                @Override public boolean syncFrame(){
                    android.os.Bundle parameters=new android.os.Bundle();
                    parameters.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME,0);
                    encoder.setParameters(parameters);
                    return true;
                }
            };
            while(video.running()){
                if(commands.apply(rates))return;
                if(SystemClock.elapsedRealtime()-lastPoll>=250 && poll(w))return;
                int idx=encoder.dequeueOutputBuffer(info,pipe.bars==null?50000:pipe.bars.draw());
                long encodedUs=System.nanoTime()/1000;
                if(idx==MediaCodec.INFO_OUTPUT_FORMAT_CHANGED){
                    MediaFormat output=encoder.getOutputFormat();
                    if(lab!=null)LabChannel.codec(lab.name,display,codec,encoder.getCodecInfo(),output);
                    video.format(encodedUs,output.getByteBuffer("csd-0"),output.getByteBuffer("csd-1"),
                            codec==1?output.getByteBuffer("csd-2"):null);
                    continue;
                }
                if(idx<0) continue;
                try{
                    if(info.size==0)continue;
                    video.buffer(encoder.getOutputBuffer(idx),info.offset,info.size,info.flags,
                            info.presentationTimeUs,encodedUs);
                } finally {encoder.releaseOutputBuffer(idx,false);}
            }
        }
    }
}
