package link;
import java.io.*;
import java.util.*;
import static link.Wire.*;

public final class Check {
    public static void main(String[] args) throws Exception {
        if(args.length>0){
            Wire w=new Wire(System.in,System.out);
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
