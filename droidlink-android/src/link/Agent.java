package link;

import android.content.Context;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Looper;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import static link.Wire.*;

public final class Agent {
    static Context shellContext() throws Exception {
        Class<?> activity=Class.forName("android.app.ActivityThread");
        Object thread=activity.getMethod("systemMain").invoke(null);
        Context system=(Context)activity.getMethod("getSystemContext").invoke(thread);
        Context shell=system.createPackageContext("com.android.shell",0);
        check(shell.getApplicationInfo().uid==android.os.Process.myUid(),"shell context unavailable");
        return shell;
    }

    static void serve(Wire w,LocalSocket channel,String expectedLab) throws Exception {
        Frame r=w.read();
        for(int seq=0;;seq++){
            r.expect(PING,0,seq);
            w.send(PONG,0,0,seq,System.nanoTime()/1000,new byte[0],0);
            r=w.read();
            if(r.type!=PING)break;
            check(seq<5,"too many clock samples");
        }
        check(r.seq==0,"bad first sequence");
        check(expectedLab==null || r.type==LAB_AUDIO || (r.display>0 && (r.type==STREAM || r.type==LIVE_TOUCH)),
                "unexpected lab command");
        switch(r.type){
            case FILE_PUT: case FILE_GET:
                // Prefix verification can legitimately be idle for a long time.
                channel.setSoTimeout(0);FilesV2.run(w,r);break;
            case TOUCH: new Input(r.display,null).run(w,r);break;
            case LIVE_TOUCH:
                channel.setSoTimeout(0);
                new Input(r.display,expectedLab).runLive(w,r,channel);
                break;
            case AUDIO: case ADAPTIVE_AUDIO: case LAB_AUDIO:
                Playback.stream(w,r,expectedLab);break;
            case STREAM:
                channel.setSoTimeout(0);
                Capture.stream(w,r,expectedLab);break;
            case CLIP_OPEN: case CLIP_TRIAL:
                channel.setSoTimeout(r.type==CLIP_TRIAL?6000:30000);
                ClipboardService.serve(w,r);break;
            case PUSH: case PULL: case GET_CLIP: case SET_CLIP: Data.run(w,r);break;
            default: throw new IOException("unknown request");
        }
    }
    // A disconnected device cannot be reached by the host cleanup handler.
    // Only remove our own expected, randomly named deployment.
    static void cleanup(String socket) {
        String path="/data/local/tmp/"+socket+".jar";
        if(path.equals(System.getenv("CLASSPATH")))new File(path).delete();
    }
    public static void main(String[] args) throws Exception {
        if(args.length==1 && args[0].equals("--debug-root")){
            DebugRoot.probe();return;
        }
        check(android.os.Process.myUid()==2000,"DroidPane requires the ADB shell UID");
        boolean lab=args.length==3 && "--lab".equals(args[1]) && args[2].matches("dl-[0-9a-f]{32}");
        check((args.length==1 || lab) && args[0].matches("dl-[0-9a-f]{32}"),"invalid socket name");
        Runtime.getRuntime().addShutdownHook(new Thread(()->cleanup(args[0])));
        try {run(args);} finally {cleanup(args[0]);}
    }
    private static void run(String[] args) throws Exception {
        if(Looper.getMainLooper()==null) Looper.prepareMainLooper();
        byte[] secret=new byte[32];
        Thread watchdog=new Thread(()->{
            try {Thread.sleep(15000);System.exit(2);}catch(InterruptedException ignored){}
        });
        watchdog.setDaemon(true);watchdog.start();
        new DataInputStream(System.in).readFully(secret);
        try(LocalServerSocket server=new LocalServerSocket(args[0])){
            System.out.println("READY");System.out.flush();
            try(LocalSocket socket=server.accept()){
                int uid=socket.getPeerCredentials().getUid();
                check(uid==2000 || uid==0,"expected adbd peer");
                socket.setSoTimeout(30000);
                Wire wire=new Wire(socket.getInputStream(),socket.getOutputStream());
                byte[] token=new byte[32];wire.in.readFully(token);
                check(MessageDigest.isEqual(token,secret),"bad session");
                watchdog.interrupt();
                try {serve(wire,socket,args.length==3?Screens.codecName(args[2]):null);}
                catch(Exception e){
                    Throwable cause=e;
                    while(cause.getCause()!=null)cause=cause.getCause();
                    byte[] msg=cause.toString().getBytes(StandardCharsets.UTF_8);
                    // Continuous streams normally end by the host closing its
                    // own socket. A failed final error reply must not turn
                    // that disconnect into an uncaught app_process crash.
                    try {wire.send(ERROR,0,0,0,0,msg,Math.min(4096,msg.length));}
                    catch(IOException peerClosed){/* Session resources close below. */}
                }
            }
        }
    }
}
