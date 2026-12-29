// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.EOFException;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.concurrent.ArrayBlockingQueue;
import static link.Wire.*;

/**
 * Keep reads off the encoder thread. The encoder owner serializes bitrate
 * commands and profile changes. A staged profile is not observable until
 * the replacement has actually started on the same display.
 */
final class VideoCommands implements AutoCloseable {
    interface Encoder {
        void bitrate(int bps);
        default boolean syncFrame(){return false;}
    }
    interface Setup { void run() throws Exception; }

    private static final int LIMIT=8;
    private final Wire wire;
    private final int display;
    private final VideoProfile original;
    private final ArrayBlockingQueue<Frame> requests=new ArrayBlockingQueue<>(LIMIT);
    private volatile IOException failure;
    private volatile boolean closed;
    private int next=1,nextProfile=1,nextSync=1,rate;
    private long lastSync;
    private boolean syncSeen;
    private Frame profileRequest;
    private VideoProfile current,staged;

    VideoCommands(Wire wire,int display,VideoProfile profile){
        this.wire=wire;this.display=display;
        original=current=profile;
        rate=profile.bps;
    }
    // Legacy bitrate-only command sessions do not negotiate profile caps.
    VideoCommands(Wire wire,int display,int bps){
        this(wire,display,new VideoProfile(8192,8192,240,200000000));
        rate=bps;
    }
    int bitrate(){return staged==null?rate:staged.bps;}
    VideoProfile desired(){return staged==null?current:staged;}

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

    synchronized void receive(Frame frame) throws IOException {
        check(frame.display==display && frame.us==0 && frame.seq!=0,"invalid stream command");
        if(frame.type==PING){
            if(!closed)wire.send(PONG,0,display,frame.seq,System.nanoTime()/1000,new byte[0],0);
            return;
        }
        if(frame.type==PROFILE){
            frame.expect(PROFILE,display,nextProfile);
            check(frame.data.length==16 && profileRequest==null,"invalid pending profile");
            check(requests.offer(frame),"too many stream changes");
            profileRequest=frame;
            if(++nextProfile==0)nextProfile=1;
            return;
        }
        if(frame.type==REQUEST_IDR){
            frame.expect(REQUEST_IDR,display,nextSync);
            check(frame.data.length==0 && requests.offer(frame),"invalid sync queue");
            if(++nextSync==0)nextSync=1;
            return;
        }
        frame.expect(BITRATE,display,next);
        check(frame.data.length==4 && requests.offer(frame),"invalid bitrate queue");
        if(++next==0)next=1;
    }

    boolean apply(Encoder encoder) throws IOException {
        if(failure!=null)throw failure;
        if(staged!=null){
            if(encoder!=null)return true;
            reply(false);
        }
        // Bound work between consecutive video frames even for a noisy peer.
        for(int i=0;i<LIMIT;i++){
            Frame frame=requests.poll();
            if(frame==null)break;
            if(frame.type==PROFILE){
                VideoProfile candidate=VideoProfile.decode(frame.data);
                if(encoder!=null && candidate.within(original)){
                    staged=candidate;
                    return true;
                }
                reply(false);
                continue;
            }
            if(frame.type==REQUEST_IDR){
                int accepted=0;
                long now=System.nanoTime();
                if(encoder!=null && (!syncSeen || now-lastSync>=400_000_000L)){
                    lastSync=now;
                    syncSeen=true;
                    try {
                        if(encoder.syncFrame())accepted=1;
                    }catch(RuntimeException unsupported){/* periodic IDRs remain available */}
                }
                // Submission is not proof of an IDR. Only an access unit
                // carrying a verified random-access picture can resume a GOP.
                wire.send(IDR_STATUS,0,display,frame.seq,System.nanoTime()/1000,
                        ByteBuffer.allocate(4).putInt(accepted).array(),4);
                continue;
            }
            int requested=ByteBuffer.wrap(frame.data).getInt();
            int accepted=0;
            if(encoder!=null && requested>=64000 && requested<=current.bps){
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
        return false;
    }

    // Only operations preparing the replacement encoder belong here. Never
    // downgrade a wire failure or a display identity change to codec refusal.
    boolean prepare(Setup setup) throws Exception {
        try {setup.run();return true;}
        catch(Exception failed){
            if(staged==null)throw failed;
            reply(false);
            return false;
        }
    }

    private synchronized void reply(boolean accepted) throws IOException {
        check(profileRequest!=null,"missing profile request");
        byte[] status=accepted?profileRequest.data:new byte[16];
        wire.send(PROFILE_STATUS,0,display,profileRequest.seq,System.nanoTime()/1000,status,16);
        profileRequest=null;
        staged=null;
    }

    // Only called after MediaCodec.start and a fresh source check. The
    // status and geometry precede every access unit from the new encoder.
    synchronized void started(Screens screens,VideoOutput output,int width,int height) throws IOException {
        synchronized(wire){
            if(staged!=null){
                current=staged;
                rate=current.bps;
                screens.bounds(current.width,current.height);
                reply(true);
            }
            output.configuration(screens.source(),width,height);
        }
    }

    @Override public synchronized void close(){
        // No pongs may follow END. Agent closes the session socket to release
        // a blocked reader after this streaming method returns.
        closed=true;
    }
}
