// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.*;
import java.nio.ByteBuffer;
import java.util.Arrays;
import java.util.Map;
import static link.Wire.*;

/** Actual command decoder and output state. Only MediaCodec setup is simulated. */
final class ProfileProbe {
    private static final int ID=17;
    private static final VideoProfile INITIAL=new VideoProfile(1920,1080,60,8000000);
    private static final VideoCommands.Encoder OK=bps->{};
    private static Frame wire(int type,int seq,byte[] data) throws IOException {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        new Wire(null,stream).send(type,0,ID,seq,0,data,data.length);
        return new Wire(new ByteArrayInputStream(stream.toByteArray()),null).read();
    }
    private static Frame profile(int seq,int w,int h,int fps,int bps) throws IOException {
        return wire(PROFILE,seq,ByteBuffer.allocate(16).putInt(w).putInt(h).putInt(fps).putInt(bps).array());
    }
    private static void denied(AudioProbe.Op op) throws Exception {
        try {op.run();throw new AssertionError("invalid command accepted");}
        catch(IOException expected){}
    }
    private static void header(ByteBuffer stream,int type,int seq,int size) throws IOException {
        check(stream.getInt()==0x444c4e4b && stream.get()==1 && stream.get()==type &&
                stream.getShort()==0 && stream.getInt()==ID && stream.getInt()==seq &&
                stream.getLong()>0 && stream.getInt()==size,"wrong header "+type);
    }
    private static void status(ByteBuffer stream,Frame request,boolean success) throws IOException {
        header(stream,PROFILE_STATUS,request.seq,16);
        byte[] reply=new byte[16];stream.get(reply);
        check(Arrays.equals(reply,success?request.data:new byte[16]),"wrong profile receipt");
    }
    private static void config(ByteBuffer stream,int seq,int width,int height) throws IOException {
        header(stream,VIDEO_CONFIG,seq,24);
        check(stream.getInt()==0 && stream.getInt()==1920 && stream.getInt()==1080 &&
                stream.getInt()==0 && stream.getInt()==width && stream.getInt()==height,"wrong geometry");
    }
    private static void rejected() throws Exception {
        for(int[] variant:new int[][]{{37,15},{37,17},{38,16},{39,4},{40,0},{40,8}})
            denied(()->wire(variant[0],1,new byte[variant[1]]));
        ByteArrayOutputStream bytes=new ByteArrayOutputStream();
        try(VideoCommands commands=new VideoCommands(new Wire(null,bytes),ID,INITIAL)){
            denied(()->commands.receive(profile(0,960,540,30,1000000)));
            denied(()->commands.receive(profile(2,960,540,30,1000000)));
            denied(()->commands.receive(new Frame(PROFILE,ID+1,1,0,new byte[16])));
            denied(()->commands.receive(new Frame(PROFILE,ID,1,1,new byte[16])));
            int seq=0;
            for(int[] v:new int[][]{{63,1080,60,8000000},{1920,1079,60,8000000},
                    {1922,1080,60,8000000},{1920,1082,60,8000000},{1920,1080,61,8000000},
                    {1920,1080,0,8000000},{1920,1080,60,8000001},{1920,1080,60,63999}}){
                Frame bad=profile(++seq,v[0],v[1],v[2],v[3]);
                commands.receive(bad);
                check(!commands.apply(OK),"invalid mode caused restart");
                status(ByteBuffer.wrap(bytes.toByteArray()),bad,false);
                bytes.reset();
            }
            Frame lost=profile(++seq,960,540,30,1000000);
            commands.receive(lost);
            check(!commands.apply(null),"missing display must reject");
            status(ByteBuffer.wrap(bytes.toByteArray()),lost,false);
            check(commands.desired()==INITIAL,"rejection changed profile");
        }
    }

    private static void switchAndRollback() throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        Wire wire=new Wire(null,stream);
        VideoOutput video=new VideoOutput(wire,ID,0,()->0,false);
        Screens screens=new Screens(ID,1920,1080);
        Screens.Mode mode=new Screens.Mode(1920,1080,0);
        screens.update(wire,Map.of(ID,mode));
        stream.reset();
        try(VideoCommands commands=new VideoCommands(wire,ID,INITIAL)){
            Frame lower=profile(1,960,540,30,2000000);
            commands.receive(wire(BITRATE,1,AudioProbe.word(4000000)));
            commands.receive(lower);
            denied(()->commands.receive(profile(2,960,540,30,2000000)));
            check(commands.apply(OK),"profile not staged");
            check(commands.bitrate()==2000000 && commands.desired().fps==30,"bad staged rate");
            check(commands.prepare(()->{}),"preparation failed");
            ByteBuffer first=ByteBuffer.wrap(stream.toByteArray());
            header(first,BITRATE_STATUS,1,4);
            check(first.getInt()==4000000 && !first.hasRemaining(),"profile acknowledged before start");
            stream.reset();
            commands.started(screens,video,960,540);
            check(commands.bitrate()==2000000 && commands.desired().bps==2000000,
                    "accepted profile did not retain its bitrate");
            check(!screens.update(wire,Map.of(ID,mode)),"fake display event");
            video.buffer(ByteBuffer.wrap(new byte[]{1}),0,1,1,7,8);
            ByteBuffer next=ByteBuffer.wrap(stream.toByteArray());
            status(next,lower,true);
            config(next,0,960,540);
            header(next,STAMP,0,8);
            check(next.getLong()==8 && next.get(next.position()+5)==VIDEO,"media before config");
            denied(()->commands.receive(lower));
            stream.reset();
            commands.receive(wire(BITRATE,2,AudioProbe.word(3000000)));
            commands.receive(wire(BITRATE,3,AudioProbe.word(1600000)));
            Frame restore=profile(2,1920,1080,60,8000000);
            commands.receive(restore);
            check(commands.apply(OK),"restore not staged");
            check(!commands.prepare(()->{throw new IllegalArgumentException("vendor codec");}),
                    "failed codec was accepted");
            check(commands.desired().width==960 && commands.bitrate()==1600000,"lost previous ABR settings");
            commands.started(screens,video,960,540);
            check(commands.bitrate()==1600000 && commands.desired().bps==2000000,
                    "rollback did not preserve current rate and ceiling");
            next=ByteBuffer.wrap(stream.toByteArray());
            header(next,BITRATE_STATUS,2,4);check(next.getInt()==0,"profile ceiling ignored");
            header(next,BITRATE_STATUS,3,4);check(next.getInt()==1600000,"ABR not applied");
            status(next,restore,false);config(next,1,960,540);
            check(!next.hasRemaining(),"duplicate status");
            denied(()->commands.prepare(()->{throw new IOException("failure without pending profile");}));
            stream.reset();
            check(screens.update(wire,Map.of(ID,new Screens.Mode(1080,1920,1))),"rotation missing");
            ByteBuffer event=ByteBuffer.wrap(stream.toByteArray());
            header(event,DISPLAY,1,24);
            check(event.getInt(44)==540 && event.getInt(48)==960,"resolution lost after rotation");
            screens.update(wire,Map.of(ID,mode));
            stream.reset();
            Frame original=profile(3,1920,1080,60,8000000);
            commands.receive(original);
            check(commands.apply(OK) && commands.prepare(()->{}),"cannot restore original profile");
            commands.started(screens,video,1920,1080);
            check(commands.bitrate()==INITIAL.bps && commands.desired().bps==INITIAL.bps,
                    "restoring the original profile changed its bitrate");
            next=ByteBuffer.wrap(stream.toByteArray());
            status(next,original,true);config(next,1,1920,1080);
            check(!next.hasRemaining(),"restore artifacts");
        }
    }
    public static void main(String[] args) throws Exception {
        rejected();switchAndRollback();
        System.out.println("JVM profile sequence, bounds, independent ABR, start-before-ack, config ordering, rollback and rotation PASS");
    }
}
