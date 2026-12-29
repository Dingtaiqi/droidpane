package link;
import java.io.*;
import java.util.*;
import static link.Wire.*;

public final class Check {
    // Exercise the exact probe script under a local shell with fake commands.
    // No su or ADB process is started by these checks.
    private static void probe(String uid,String display,String input,int exit) throws Exception {
        String fake="id() { echo "+uid+"; }; dumpsys() { if [ \"$1\" = display ]; then "
            + display + "; else " + input + "; fi; }; ";
        Process p=new ProcessBuilder("/bin/bash","-c",fake+DebugRoot.COMMAND).start();
        String out=new String(p.getInputStream().readAllBytes(),java.nio.charset.StandardCharsets.UTF_8);
        check(p.waitFor()==exit,"unexpected probe exit");
        if(exit==0) check(out.equals("uid=0\n[display]\nmDisplayId=0\n[input]\nDispatchEnabled=1\n"),"probe output");
        else check(out.isEmpty(),"unexpected successful probe report");
    }
    public static void main(String[] args) throws Exception {
        if(args.length>0){
            Wire w=new Wire(System.in,System.out);
            if(args[0].equals("media")){
                w.read().expect(AUDIO,0,0);
                PcmOutput pcm=new PcmOutput(w);
                short[] samples=new short[960];
                for(int i=0;i<samples.length;i++)samples[i]=(short)(-32768+i*61);
                pcm.packet(samples,1_020_000,960,1_020_000_000L);
                pcm.packet(samples,1_020_000,0,0); // Two batched reads, timestamp unavailable.
                pcm.packet(samples,1_030_000,123456789,Long.MAX_VALUE); // Bad hardware position.
                pcm.packet(samples,1_140_000,0,0); // Preserve a long discontinuity.
                try(VideoCommands commands=new VideoCommands(w,17,8000000)){
                    commands.receive(w.read());
                    commands.apply(bps->{if(bps!=2000000)throw new AssertionError("bitrate endian");});
                }
                new Controls(new ControlsProbe(),17,true).apply(w,w.read());
                return;
            }
            if(args[0].equals("sync")){
                try(VideoCommands c=new VideoCommands(w,17,8_000_000)){
                    c.receive(w.read());
                    c.apply(new VideoCommands.Encoder(){
                        public void bitrate(int n){throw new AssertionError();}
                        public boolean syncFrame(){return true;}
                    });
                    c.receive(w.read());
                    c.apply(null);
                }
                return;
            }
            if(args[0].equals("clipboard")){ClipboardProbe.interop(w);return;}
            if(args[0].equals("controls")){ControlsProbe.run(w);return;}
            if(args[0].equals("files")){
                try{FilesV2.run(w,w.read());}
                catch(Exception e){
                    byte[] msg=e.toString().getBytes(java.nio.charset.StandardCharsets.UTF_8);
                    w.send(ERROR,0,0,0,0,msg,msg.length);
                }
                return;
            }
            if(args[0].equals("reject")){
                try{w.read();throw new AssertionError("malformed frame accepted");}
                catch(IOException expected){return;}
            }
            if(args[0].equals("wire")){
                for(int kind:new int[]{PING,ACK,END,GET_CLIP,SET_CLIP,STREAM,TOUCH,PUSH,PULL,FILE_GET,FILE_PUT,PROCEED,BLOCK,DIGEST,PROFILE,ADAPTIVE_AUDIO,LAB_AUDIO}){
                    w.read().expect(kind,7,99);w.empty(ACK,7,99);
                }
                for(int[] pair:new int[][]{{PONG,0},{DISPLAY,24},{STAMP,8},{VIDEO,17},{PREFIX,40},{PROFILE_STATUS,16}}){
                    w.send(pair[0],0,7,99,123,new byte[pair[1]],pair[1]);
                }
                w.send(ERROR,0,0,0,0,"diagnostic".getBytes(java.nio.charset.StandardCharsets.UTF_8),10);
                return;
            }
            Gesture g=new Gesture();
            Frame f;
            int seq=0;
            do {
                f=w.read();
                f.expect(TOUCH,17,seq++);
                g.update(f);
            } while(!g.active.isEmpty());
            ByteArrayOutputStream result=new ByteArrayOutputStream();
            w.receive(result,2*CHUNK);
            w.transmit(new ByteArrayInputStream(result.toByteArray()),2*CHUNK);
            return;
        }
        ByteArrayOutputStream changes=new ByteArrayOutputStream();
        Wire displayWire=new Wire(null,changes);
        Screens screens=new Screens(17,720,1280);
        Map<Integer,Screens.Mode> displays=Map.of(17,new Screens.Mode(1080,1920,0));
        check(screens.update(displayWire,displays),"target missing");
        check(!screens.update(displayWire,displays),"duplicate event");
        check(screens.update(displayWire,Map.of(17,new Screens.Mode(720,1280,0))),"resize");
        check(screens.update(displayWire,Map.of(17,new Screens.Mode(1280,720,1))),"rotate");
        check(Arrays.equals(screens.source().encoded(720,1280),new int[]{1280,720}),"rotation bounds");
        check(screens.update(displayWire,Map.of()),"remove");
        check(screens.source()==null && changes.size()==4*52,"event sequence");
        System.out.println("JVM display add/resize/rotation/removal PASS");
        String display="echo mDisplayId=0",input="echo DispatchEnabled=1";
        probe("2000",display,input,71);
        probe("0","echo unrelated",input,74);
        probe("0",display,"echo unrelated",76);
        probe("0",display+"; return 1",input,73);
        probe("0",display,input+"; return 1",75);
        probe("0",display,input,0);
        System.out.println("JVM mock probe UID + empty/failed sections + success PASS");
        ByteArrayOutputStream out=new ByteArrayOutputStream();
        Wire w=new Wire(null,out);
        w.send(VIDEO,3,7,42,60,new byte[]{33},1);
        check(Arrays.equals(out.toByteArray(), new byte[]{
            68,76,78,75,1,6,0,3,0,0,0,7,0,0,0,42,0,0,0,0,0,0,0,60,0,0,0,1,33}),"golden");
        out.reset();
        byte[] src=new byte[CHUNK+127];
        new Random(7).nextBytes(src);
        w.transmit(new ByteArrayInputStream(src),src.length);
        byte[] raw=out.toByteArray();out.reset();
        new Wire(new ByteArrayInputStream(raw),null).receive(out,src.length);
        check(Arrays.equals(out.toByteArray(),src),"block mismatch");
        raw[29]^=1;
        try {new Wire(new ByteArrayInputStream(raw),null).receive(out,src.length);throw new AssertionError("digest accepted");}
        catch(IOException e){check("digest mismatch".equals(e.getMessage()),"error type");}
        Gesture g=new Gesture();
        byte[] p=new byte[13];p[2]=1;
        g.update(new Frame(TOUCH,0,0,0,p));
        try {g.update(new Frame(TOUCH,0,1,0,p));throw new AssertionError("duplicate DOWN");}
        catch(IOException expected){}
        p[0]=1;g.update(new Frame(TOUCH,0,1,10000,p));
        check(g.active.isEmpty(),"gesture");
        System.out.println("JVM golden + block roundtrip + corruption rejection + touch state PASS");
    }
}
