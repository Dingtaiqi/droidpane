package link;

import java.io.*;
import java.nio.ByteBuffer;
import java.nio.channels.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.security.MessageDigest;
import static link.Wire.*;

/** One command per channel. The receiver keeps no more than one file block
 * in memory. A resumed transfer never trusts persisted digest state. */
final class FilesV2 {
    static void run(Wire w,Frame f) throws Exception {
        f.expect(f.type,0,0);
        ByteBuffer data=ByteBuffer.wrap(f.data);
        int keep=data.get();
        long amount=data.getLong();
        String name=StandardCharsets.UTF_8.newDecoder().decode(data).toString();
        File path=new File(name);
        check((keep==0||keep==1) && amount>=0 && name.indexOf(0)<0 &&
              path.isAbsolute() && path.getParentFile()!=null,"bad file request");
        if(f.type==FILE_PUT)put(w,path,amount,keep==1);
        else {
            check(f.type==FILE_GET && path.isFile() && (keep==1 || amount==0),"invalid source");
            try(FileInputStream src=new FileInputStream(path)){
                long total=src.getChannel().size();
                check(amount<=total,"offset exceeds source");
                MessageDigest hash=verify(w,src,amount,total);
                byte[] block=new byte[CHUNK];int seq=0;
                for(long done=amount;done<total;){
                    int n=src.read(block,0,(int)Math.min(CHUNK,total-done));
                    check(n>0,"source shrank");
                    w.send(BLOCK,0,0,seq++,0,block,n);
                    check(seq!=0,"file sequence exhausted");
                    hash.update(block,0,n);done+=n;
                }
                check(src.read()==-1,"source grew");
                w.send(DIGEST,0,0,seq,0,hash.digest(),32);
            }
        }
    }
    private static MessageDigest verify(Wire w,InputStream src,long offset,long response) throws Exception {
        MessageDigest hash=MessageDigest.getInstance("SHA-256");
        MessageDigest prefix=MessageDigest.getInstance("SHA-256");
        byte[] block=new byte[CHUNK];
        for(long n=0;n<offset;){
            int count=src.read(block,0,(int)Math.min(CHUNK,offset-n));
            check(count>0,"short prefix");
            prefix.update(block,0,count);hash.update(block,0,count);n+=count;
        }
        byte[] reply=ByteBuffer.allocate(40).putLong(response).put(prefix.digest()).array();
        w.send(PREFIX,0,0,0,0,reply,40);
        w.read().expect(PROCEED,0,0);
        return hash;
    }
    private static void put(Wire w,File path,long total,boolean keep) throws Exception {
        check(!Files.exists(path.toPath(),LinkOption.NOFOLLOW_LINKS),"destination exists");
        File stage=keep?new File(path.getParentFile(),"."+path.getName()+".droidlink.part"):
                File.createTempFile(".droidlink-",".part",path.getParentFile());
        try {
            if(keep && !stage.createNewFile())
                check(Files.isRegularFile(stage.toPath(),LinkOption.NOFOLLOW_LINKS),"invalid partial file");
            try(FileChannel channel=FileChannel.open(stage.toPath(),StandardOpenOption.READ,
                    StandardOpenOption.WRITE,LinkOption.NOFOLLOW_LINKS);FileLock lock=channel.tryLock()){
                check(lock!=null,"transfer in progress");
                long offset=channel.size();
                check(offset<=total && (keep||offset==0),"invalid offset");
                MessageDigest hash=verify(w,Channels.newInputStream(channel),offset,offset);
                OutputStream dst=Channels.newOutputStream(channel);
                long done=offset;
                for(int seq=0;;seq++){
                    Frame frame=w.read();
                    if(frame.type==DIGEST){
                        frame.expect(DIGEST,0,seq);
                        if(done!=total || !MessageDigest.isEqual(frame.data,hash.digest())){
                            channel.truncate(offset);
                            throw new IOException("file size or SHA-256 mismatch");
                        }
                        channel.force(true);break;
                    }
                    frame.expect(BLOCK,0,seq);
                    check(seq!=-1 && frame.data.length<=total-done,"declared file size exceeded");
                    dst.write(frame.data);hash.update(frame.data);done+=frame.data.length;
                }
                check(channel.size()==total,"unexpected staging size");
                Files.move(stage.toPath(),path.toPath());
            }
            w.empty(ACK,0,0);
        } finally {if(!keep)stage.delete();}
    }
}
