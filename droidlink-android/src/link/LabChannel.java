package link;

import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.os.Handler;
import android.view.InputEvent;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import static link.Wire.*;

/** A live shell-owned lab must own the same random name as its private display.
 * This test endpoint has no InputManager, clipboard, activity or window session. */
final class LabChannel implements AutoCloseable {
    private final LocalServerSocket socket;
    private final int display;
    private final Handler ui;
    private final View view;

    LabChannel(String name,int display,Handler ui,View view) throws IOException {
        socket=new LocalServerSocket(name);
        this.display=display;
        this.ui=ui;
        this.view=view;
        Thread listener=new Thread(this::serve,"DroidPane lab");
        listener.setDaemon(true);
        listener.start();
    }

    private void serve(){
        for(;;){
            LocalSocket peer;
            try {peer=socket.accept();}
            catch(IOException closed){return;}
            try(LocalSocket client=peer){
                if(client.getPeerCredentials().getUid()!=2000)continue;
                client.setSoTimeout(500);
                DataOutputStream out=new DataOutputStream(client.getOutputStream());
                out.writeInt(display);
                DataInputStream in=new DataInputStream(client.getInputStream());
                int type=in.read();
                if(type<0 || view==null)continue; // A viewer only verifies the display ID.
                FutureTask<Boolean> delivery=read(type,in);
                if(ui.post(delivery) && delivery.get(500,TimeUnit.MILLISECONDS))out.writeByte(ACK);
            } catch(Exception rejected){/* Closing this peer rejects the request without forwarding it. */}
        }
    }

    // Only fixed, validated numeric fields cross the socket. Reconstruct the
    // same Android event on the UI thread. Never unmarshal arbitrary Parcels.
    private FutureTask<Boolean> read(int type,DataInputStream in) throws IOException {
        if(type==KEY){
            int action=in.readInt(),code=in.readInt();
            check((action==KeyEvent.ACTION_DOWN || action==KeyEvent.ACTION_UP)
                    && Controls.neutral(code,0),"lab key");
            return new FutureTask<>(()->{
                KeyEvent key=Input.keyEvent(action,code,0);
                new Input.Binding().bind(key,display);
                return !view.isAttachedToWindow() && view.dispatchKeyEvent(key);
            });
        }
        check(type==SCROLL,"lab control");
        int x=in.readInt(),y=in.readInt(),v=in.readInt(),h=in.readInt();
        check(Controls.wheel(x,y,v,h),"lab wheel");
        return new FutureTask<>(()->{
            MotionEvent wheel=Input.scrollEvent(x,y,v,h);
            try {
                new Input.Binding().bind(wheel,display);
                return !view.isAttachedToWindow() && view.dispatchGenericMotionEvent(wheel);
            } finally {wheel.recycle();}
        });
    }

    static void verify(String name,int expected) throws IOException {send(name,expected,null);}

    static void send(String name,int expected,InputEvent event) throws IOException {
        try(LocalSocket client=new LocalSocket()){
            client.connect(new LocalSocketAddress(name,LocalSocketAddress.Namespace.ABSTRACT));
            client.setSoTimeout(1000);
            check(client.getPeerCredentials().getUid()==2000,"lab owner mismatch");
            DataInputStream in=new DataInputStream(client.getInputStream());
            check(in.readInt()==expected,"lab display mismatch");
            if(event==null)return;
            DataOutputStream out=new DataOutputStream(client.getOutputStream());
            if(event instanceof KeyEvent){
                KeyEvent key=(KeyEvent)event;
                check(Controls.neutral(key.getKeyCode(),key.getMetaState()),"lab key");
                out.writeByte(KEY);
                out.writeInt(key.getAction());
                out.writeInt(key.getKeyCode());
            } else {
                MotionEvent wheel=(MotionEvent)event;
                check(wheel.getActionMasked()==MotionEvent.ACTION_SCROLL,"lab wheel");
                out.writeByte(SCROLL);
                out.writeInt(Math.round(wheel.getX()));
                out.writeInt(Math.round(wheel.getY()));
                out.writeInt(Math.round(wheel.getAxisValue(MotionEvent.AXIS_VSCROLL)*120));
                out.writeInt(Math.round(wheel.getAxisValue(MotionEvent.AXIS_HSCROLL)*120));
            }
            check(in.read()==ACK,"lab control rejected");
        }
    }

    @Override public void close() throws IOException {socket.close();}
}
