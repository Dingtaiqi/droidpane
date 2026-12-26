package link;

import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Looper;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import static link.Wire.*;

public final class Agent {
    static void serve(Wire w) throws Exception {
        Frame ping=w.read();ping.expect(PING,0,0);
        w.send(PONG,0,0,0,ping.us,new byte[0],0);
        Frame r=w.read();
        check(r.seq==0,"bad first sequence");
        switch(r.type){
            case TOUCH: new Input().run(w,r);break;
            case STREAM: Capture.stream(w,r);break;
            case PUSH: case PULL: case GET_CLIP: case SET_CLIP: Data.run(w,r);break;
            default: throw new IOException("unknown request");
        }
    }
    public static void main(String[] args) throws Exception {
        if(args.length==1 && args[0].equals("--debug-root")){
            DebugRoot.probe();return;
        }
        check(args.length==1 && args[0].matches("dl-[0-9a-f]{32}"),"invalid socket name");
        if(Looper.getMainLooper()==null) Looper.prepareMainLooper();
        byte[] secret=new byte[32];
        new DataInputStream(System.in).readFully(secret);
        Thread watchdog=new Thread(()->{
            try {Thread.sleep(15000);System.exit(2);}catch(InterruptedException ignored){}
        });
        watchdog.setDaemon(true);watchdog.start();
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
                try {serve(wire);}
                catch(Exception e){
                    Throwable cause=e;
                    while(cause.getCause()!=null)cause=cause.getCause();
                    byte[] msg=cause.toString().getBytes(StandardCharsets.UTF_8);
                    wire.send(ERROR,0,0,0,0,msg,Math.min(4096,msg.length));
                }
            }
        }
    }
}
