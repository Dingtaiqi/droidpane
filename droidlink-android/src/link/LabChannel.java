package link;

import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import static link.Wire.check;

/** Test sources must have both a shell-owned private display and a live,
 * separately started shell fixture owning the same random abstract name. */
final class LabChannel implements AutoCloseable {
    private final LocalServerSocket socket;
    private final int display;

    LabChannel(String name,int display) throws IOException {
        socket=new LocalServerSocket(name);
        this.display=display;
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
                new DataOutputStream(client.getOutputStream()).writeInt(display);
            } catch(IOException disconnected){/* The display lifetime is independent of viewers. */}
        }
    }

    static void verify(String name,int expected) throws IOException {
        try(LocalSocket client=new LocalSocket()){
            client.connect(new LocalSocketAddress(name,LocalSocketAddress.Namespace.ABSTRACT));
            client.setSoTimeout(1000);
            check(client.getPeerCredentials().getUid()==2000,"lab owner mismatch");
            check(new DataInputStream(client.getInputStream()).readInt()==expected,"lab display mismatch");
        }
    }

    @Override public void close() throws IOException {socket.close();}
}
