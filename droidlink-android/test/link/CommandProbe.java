// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import static link.Wire.*;

/** Exercise the same request decoder, command queue and output monitor as the codec. */
final class CommandProbe {
    private static Frame request(int seq,int bps) throws IOException {
        ByteArrayOutputStream bytes=new ByteArrayOutputStream();
        new Wire(null,bytes).send(BITRATE,0,17,seq,0,ByteBuffer.allocate(4).putInt(bps).array(),4);
        return new Wire(new ByteArrayInputStream(bytes.toByteArray()),null).read();
    }
    private static void reject(VideoCommands commands,Frame invalid) throws IOException {
        try {commands.receive(invalid);throw new AssertionError("accepted invalid command");}
        catch(IOException expected){}
    }
    private static void header(ByteBuffer bytes,int kind,int seq,int size) throws IOException {
        check(bytes.getInt()==0x444c4e4b && bytes.get()==1 && bytes.get()==kind &&
                bytes.getShort()==0 && bytes.getInt()==17 && bytes.getInt()==seq &&
                bytes.getLong()!=0 && bytes.getInt()==size,"command header");
    }

    private static void rates() throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        Wire wire=new Wire(null,stream);
        try(VideoCommands commands=new VideoCommands(wire,17,8_000_000)){
            reject(commands,request(0,64000));
            reject(commands,request(2,64000));
            reject(commands,new Frame(KEY,17,1,0,new byte[8]));
            reject(commands,new Frame(PING,18,1,0,new byte[0]));
            reject(commands,new Frame(PING,17,1,1,new byte[0]));
            reject(commands,new Frame(PING,17,0,0,new byte[0]));
            commands.receive(new Frame(PING,17,349,0,new byte[0]));
            int[] inputs={63999,64000,-1,200000001,200000000,64001,4800000,1000000};
            int[] expected={0,64000,0,0,200000000,0,4800000,1000000};
            int[] changes={0};
            for(int i=0;i<inputs.length;i++)commands.receive(request(i+1,inputs[i]));
            check(commands.bitrate()==8_000_000,"rate changed outside encoder thread");
            reject(commands,request(9,1000000));
            commands.apply(bps->{
                changes[0]++;
                if(bps==64001)throw new IllegalStateException("codec rejected");
            });
            check(commands.bitrate()==1000000 && changes[0]==5,"invalid bitrate reached codec");
            commands.receive(request(9,2000000));
            commands.apply(null);
            commands.receive(request(10,64001));
            commands.apply(bps->{throw new IllegalArgumentException("denied");});
            check(commands.bitrate()==1000000,"rejected rate persisted on restart");
            ByteBuffer bytes=ByteBuffer.wrap(stream.toByteArray());
            header(bytes,PONG,349,0);
            for(int i=0;i<10;i++){
                header(bytes,BITRATE_STATUS,i+1,4);
                check(bytes.getInt()==(i<8?expected[i]:0),"bitrate status");
            }
            check(!bytes.hasRemaining(),"unexpected reply");
        }
    }

    private static void pairs() throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        Wire wire=new Wire(null,stream);
        VideoOutput video=new VideoOutput(wire,17,1,()->0,false);
        int count=2048;
        try(VideoCommands commands=new VideoCommands(wire,17,900000)){
            FutureTask<Void> pings=new FutureTask<>(()->{
                for(int n=1;n<=count;n++)commands.receive(new Frame(PING,17,n,0,new byte[0]));
                return null;
            });
            new Thread(pings).start();
            ByteBuffer idr=ByteBuffer.wrap(new byte[]{0,0,0,1,0x65});
            for(int n=0;n<count;n++)video.buffer(idr,0,5,1,n+1,n+2);
            pings.get(5,TimeUnit.SECONDS);
            commands.close();
            commands.receive(new Frame(PING,17,count+1,0,new byte[0]));
        }
        ByteBuffer bytes=ByteBuffer.wrap(stream.toByteArray());
        int videos=0,pongs=0;
        while(bytes.hasRemaining()){
            if(bytes.get(bytes.position()+5)==PONG){
                header(bytes,PONG,++pongs,0);
                continue;
            }
            header(bytes,STAMP,videos,8);
            check(bytes.getLong()==videos+2,"bad STAMP");
            check(bytes.getInt()==0x444c4e4b && bytes.get()==1 && bytes.get()==VIDEO &&
                    bytes.getShort()==1 && bytes.getInt()==17 && bytes.getInt()==videos &&
                    bytes.getLong()==videos+1 && bytes.getInt()==5 && bytes.getInt()==1 &&
                    bytes.get()==0x65,"interleaved STAMP/VIDEO");
            videos++;
        }
        check(videos==count && pongs==count,"lost or extra wire pairs");
    }

    private static void idr() throws Exception {
        ByteArrayOutputStream stream=new ByteArrayOutputStream();
        Wire wire=new Wire(null,stream);
        int[] calls={0};
        try(VideoCommands c=new VideoCommands(wire,17,4_000_000)){
            reject(c,new Frame(REQUEST_IDR,17,0,0,new byte[0]));
            reject(c,new Frame(REQUEST_IDR,18,1,0,new byte[0]));
            reject(c,new Frame(REQUEST_IDR,17,1,0,new byte[1]));
            c.receive(new Frame(REQUEST_IDR,17,1,0,new byte[0]));
            reject(c,new Frame(REQUEST_IDR,17,1,0,new byte[0]));
            c.receive(request(1,3_000_000));
            c.receive(new Frame(REQUEST_IDR,17,2,0,new byte[0]));
            check(calls[0]==0,"codec touched from command reader");
            c.apply(new VideoCommands.Encoder(){
                public void bitrate(int n){if(n!=3_000_000)throw new AssertionError();}
                public boolean syncFrame(){calls[0]++;return true;}
            });
            check(calls[0]==1 && c.bitrate()==3_000_000,"sync not rate limited");
        }
        try(VideoCommands c=new VideoCommands(wire,17,4_000_000)){
            c.receive(new Frame(REQUEST_IDR,17,1,0,new byte[0]));
            c.apply(new VideoCommands.Encoder(){
                public void bitrate(int n){}
                public boolean syncFrame(){throw new IllegalStateException("unsupported");}
            });
            c.receive(new Frame(REQUEST_IDR,17,2,0,new byte[0]));
            c.apply(null);
        }
        ByteBuffer bytes=ByteBuffer.wrap(stream.toByteArray());
        for(int[] item:new int[][]{{IDR_STATUS,1,1},{BITRATE_STATUS,1,3_000_000},{IDR_STATUS,2,0},
                                 {IDR_STATUS,1,0},{IDR_STATUS,2,0}}){
            header(bytes,item[0],item[1],4);
            check(bytes.getInt()==item[2],"bad sync response or independent command sequence");
        }
        check(!bytes.hasRemaining(),"trailing command bytes");
        System.out.println("JVM IDR order, independent bitrate sequence, rate limit and refusal PASS");
    }

    public static void main(String[] args) throws Exception {
        idr();
        rates();
        pairs();
        System.out.println("JVM bitrate bounds, queue limits, codec refusal and 2048 concurrent PONG/video pairs PASS");
    }
}
