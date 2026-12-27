// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.EOFException;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.concurrent.ArrayBlockingQueue;
import static link.Wire.*;

/**
 * Keep reads off the encoder thread. An old client need never send another
 * byte after STREAM. Only the encoder owner may call setParameters, so a
 * change cannot race a release/restart on rotation.
 */
final class VideoCommands implements AutoCloseable {
    interface Encoder { void bitrate(int bps); }
    private static final int LIMIT=8;
    private final Wire wire;
    private final int display;
    private final ArrayBlockingQueue<Frame> requests=new ArrayBlockingQueue<>(LIMIT);
    private volatile IOException failure;
    private volatile boolean closed;
    private int next=1,rate;

    VideoCommands(Wire wire,int display,int bps){
        this.wire=wire;this.display=display;rate=bps;
    }
    int bitrate(){return rate;}

    void start(){
        Thread reader=new Thread(()->{
            try {
                while(!closed)receive(wire.read());
            } catch(EOFException end){
                // A receive-only host may half-close the socket.
            } catch(IOException invalid){
                failure=invalid;
            }
        },"DroidPane stream commands");
        reader.setDaemon(true);
        reader.start();
    }

    void receive(Frame frame) throws IOException {
        check(frame.display==display && frame.us==0 && frame.seq!=0,"invalid stream command");
        if(frame.type==PING){
            synchronized(wire){
                if(!closed)wire.send(PONG,0,display,frame.seq,System.nanoTime()/1000,new byte[0],0);
            }
            return;
        }
        frame.expect(BITRATE,display,next);
        check(requests.offer(frame),"too many bitrate changes");
        if(++next==0)next=1;
    }

    void apply(Encoder encoder) throws IOException {
        if(failure!=null)throw failure;
        // Bound work between consecutive video frames even for a noisy peer.
        for(int i=0;i<LIMIT;i++){
            Frame frame=requests.poll();
            if(frame==null)break;
            int requested=ByteBuffer.wrap(frame.data).getInt();
            int accepted=0;
            if(encoder!=null && requested>=64000 && requested<=200000000){
                try {
                    encoder.bitrate(requested);
                    accepted=rate=requested;
                } catch(RuntimeException rejected){
                    // Unsupported vendor codecs must keep encoding at the
                    // last accepted setting, including after a rotation.
                }
            }
            wire.send(BITRATE_STATUS,0,display,frame.seq,System.nanoTime()/1000,
                    ByteBuffer.allocate(4).putInt(accepted).array(),4);
        }
    }

    @Override public void close(){
        // No pongs may follow END. Agent closes the session socket to release
        // a blocked reader after this streaming method returns.
        synchronized(wire){closed=true;}
    }
}
