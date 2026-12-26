package link;

import android.hardware.display.*;
import android.media.*;
import android.os.SystemClock;
import android.view.Surface;
import java.nio.ByteBuffer;
import static link.Wire.*;

final class Capture {
    static void stream(Wire w, Frame request) throws Exception {
        ByteBuffer b=ByteBuffer.wrap(request.data);
        int width=b.getInt(),height=b.getInt(),fps=b.getInt(),bps=b.getInt(),
            seconds=b.getInt(),codec=b.getInt();
        check(width>=64 && width<=8192 && height>=64 && height<=8192 &&
            (width|height)%2==0 && fps>=1 && fps<=240 && bps>=64000 &&
            bps<=200000000 && seconds>=1 && seconds<=600 && (codec==0||codec==1),"invalid stream config");
        Capture c=new Capture();
        c.screens=new Screens(request.display,width,height);
        long until=SystemClock.elapsedRealtime()+1000L*seconds;
        c.poll(w,request.display);
        while(SystemClock.elapsedRealtime()<until){
            Screens.Mode mode=c.screens.source();
            if(mode==null){
                SystemClock.sleep(250);
                c.poll(w,request.display);
                continue;
            }
            int[] size=mode.encoded(width,height);
            c.capture(w,request.display,size[0],size[1],fps,bps,until,codec);
        }
        w.empty(END,request.display,c.seq);
    }

    private Screens screens;
    private int seq;
    private long lastPoll, lastMessage;

    private boolean poll(Wire w,int display) throws Exception {
        lastPoll=SystemClock.elapsedRealtime();
        if(lastPoll-lastMessage>=1000){
            w.empty(PONG,display,seq);lastMessage=lastPoll;
        }
        return screens.update(w,Screens.snapshot());
    }

    private void capture(Wire w,int display,int width,int height,int fps,int bps,long until,int codec) throws Exception {
        String mime=codec==0?MediaFormat.MIMETYPE_VIDEO_AVC:MediaFormat.MIMETYPE_VIDEO_HEVC;
        MediaFormat fmt=MediaFormat.createVideoFormat(mime,width,height);
        fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT,MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
        fmt.setInteger(MediaFormat.KEY_FRAME_RATE,fps);
        fmt.setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER,fps);
        fmt.setInteger(MediaFormat.KEY_BIT_RATE,bps);
        fmt.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL,1);
        fmt.setInteger(MediaFormat.KEY_MAX_B_FRAMES,0);
        fmt.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER,1000000L/fps);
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
        try {
            encoder.configure(fmt,null,null,MediaCodec.CONFIGURE_FLAG_ENCODE);
            surface=encoder.createInputSurface();
            mirror=(VirtualDisplay)DisplayManager.class.getMethod("createVirtualDisplay",
                String.class,int.class,int.class,int.class,Surface.class)
                .invoke(null,"DroidLink",width,height,display,surface);
            check(mirror!=null,"mirror unavailable");
            encoder.start();
            MediaCodec.BufferInfo info=new MediaCodec.BufferInfo();
            byte[] bytes=new byte[65536];
            while(SystemClock.elapsedRealtime()<until){
                if(SystemClock.elapsedRealtime()-lastPoll>=250 && poll(w,display)) return;
                int idx=encoder.dequeueOutputBuffer(info,50000);
                long encodedUs=System.nanoTime()/1000;
                if(idx<0) continue;
                try{
                    if(info.size==0) continue;
                    check(info.size>0 && info.size<=MAX,"video frame too large");
                    if(bytes.length<info.size)bytes=new byte[info.size];
                    ByteBuffer data=encoder.getOutputBuffer(idx);
                    // The Android boot class path exposes the Buffer-returning
                    // methods, unlike javac's covariant ByteBuffer overloads.
                    java.nio.Buffer bounds=data;
                    bounds.limit(info.offset+info.size);
                    bounds.position(info.offset);
                    data.get(bytes,0,info.size);
                    lastMessage=SystemClock.elapsedRealtime();
                    byte[] stamp=ByteBuffer.allocate(8).putLong(encodedUs).array();
                    w.send(STAMP,0,display,seq,System.nanoTime()/1000,stamp,8);
                    w.send(VIDEO,info.flags&3,display,seq++,info.presentationTimeUs,bytes,info.size);
                } finally {encoder.releaseOutputBuffer(idx,false);}
            }
        } finally {
            try {if(mirror!=null)mirror.release();}
            finally { try {if(surface!=null)surface.release();} finally { encoder.release(); } }
        }
    }
}
