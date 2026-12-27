package link;

import android.hardware.display.*;
import android.media.*;
import android.os.SystemClock;
import android.view.Surface;
import java.nio.ByteBuffer;
import static link.Wire.*;

final class Capture {
    static void stream(Wire w,Frame request,String expectedLab) throws Exception {
        ByteBuffer b=ByteBuffer.wrap(request.data);
        int width=b.getInt(),height=b.getInt(),fps=b.getInt(),bps=b.getInt(),
            seconds=b.getInt(),codec=b.getInt();
        check(width>=64 && width<=8192 && height>=64 && height<=8192 &&
            (width|height)%2==0 && fps>=1 && fps<=240 && bps>=64000 &&
            bps<=200000000 && (codec==0||codec==1),"invalid stream config");
        Capture c=new Capture();
        c.reader=new Screens.Reader();
        c.screens=new Screens(request.display,width,height);
        c.video=new VideoOutput(w,request.display,seconds,SystemClock::elapsedRealtime,codec==1);
        try(VideoCommands control=new VideoCommands(w,request.display,bps)){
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
                int[] size=mode.encoded(width,height);
                c.capture(w,request.display,size[0],size[1],fps,control.bitrate(),codec);
            }
        }
        c.video.end();
    }

    private Screens.Mode lab;
    private Screens.Reader reader;
    private Screens screens;
    private VideoOutput video;
    private VideoCommands commands;
    private long lastPoll;

    private boolean poll(Wire w) throws Exception {
        lastPoll=SystemClock.elapsedRealtime();
        video.heartbeat();
        return screens.update(w,reader.snapshot());
    }

    private void capture(Wire w,int display,int width,int height,int fps,int bps,int codec) throws Exception {
        String mime=codec==0?MediaFormat.MIMETYPE_VIDEO_AVC:MediaFormat.MIMETYPE_VIDEO_HEVC;
        MediaFormat fmt=MediaFormat.createVideoFormat(mime,width,height);
        fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT,MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
        fmt.setInteger(MediaFormat.KEY_FRAME_RATE,fps);
        fmt.setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER,fps);
        fmt.setInteger(MediaFormat.KEY_BIT_RATE,bps);
        fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL,1);
        fmt.setInteger(MediaFormat.KEY_MAX_B_FRAMES,0);
        // A timeout exactly one frame long races normal presentation jitter.
        // EGL already submits continuously. Only a stalled mirror needs repeats.
        if(lab==null)fmt.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER,2000000L/fps);
        fmt.setInteger(MediaFormat.KEY_COLOR_STANDARD,MediaFormat.COLOR_STANDARD_BT709);
        fmt.setInteger(MediaFormat.KEY_COLOR_TRANSFER,MediaFormat.COLOR_TRANSFER_SDR_VIDEO);
        fmt.setInteger(MediaFormat.KEY_COLOR_RANGE,MediaFormat.COLOR_RANGE_LIMITED);
        String name=null;
        for(MediaCodecInfo ci:new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()){
            if(!ci.isEncoder() || !ci.isHardwareAccelerated()) continue;
            for(String type:ci.getSupportedTypes()) if(type.equalsIgnoreCase(mime) &&
                ci.getCapabilitiesForType(type).getVideoCapabilities().areSizeAndRateSupported(width,height,fps)){
                name=ci.getName();break;
            }
            if(name!=null)break;
        }
        check(name!=null,"no matching hardware encoder");
        MediaCodec encoder=MediaCodec.createByCodecName(name);
        Surface surface=null;
        VirtualDisplay mirror=null;
        CodecBars bars=null;
        try {
            encoder.configure(fmt,null,null,MediaCodec.CONFIGURE_FLAG_ENCODE);
            surface=encoder.createInputSurface();
            if(poll(w))return;
            if(lab==null){
                mirror=(VirtualDisplay)DisplayManager.class.getMethod("createVirtualDisplay",
                    String.class,int.class,int.class,int.class,Surface.class)
                    .invoke(null,"DroidLink",width,height,display,surface);
                check(mirror!=null,"mirror unavailable");
            } else bars=new CodecBars(surface,width,height,fps);
            encoder.start();
            if(poll(w))return;
            video.configuration(screens.source(),width,height);
            MediaCodec.BufferInfo info=new MediaCodec.BufferInfo();
            VideoCommands.Encoder rates=requested->{
                android.os.Bundle parameters=new android.os.Bundle();
                parameters.putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE,requested);
                encoder.setParameters(parameters);
            };
            while(video.running()){
                commands.apply(rates);
                if(SystemClock.elapsedRealtime()-lastPoll>=250 && poll(w)) return;
                int idx=encoder.dequeueOutputBuffer(info,bars==null?50000:bars.draw());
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
                    if(info.size==0) continue;
                    video.buffer(encoder.getOutputBuffer(idx),info.offset,info.size,info.flags,
                            info.presentationTimeUs,encodedUs);
                } finally {encoder.releaseOutputBuffer(idx,false);}
            }
        } finally {
            try {
                if(bars!=null)bars.close();
                if(mirror!=null)mirror.release();
            }
            finally { try {if(surface!=null)surface.release();} finally { encoder.release(); } }
        }
    }
}
