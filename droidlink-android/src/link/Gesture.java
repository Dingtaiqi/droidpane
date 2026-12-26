package link;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.*;
import static link.Wire.check;

/** Platform-independent validation before constructing MotionEvent. */
final class Gesture {
    int[] ids,x,y;
    int action,index;
    long ms;
    final List<Integer> active=new ArrayList<>();

    void update(Wire.Frame frame) throws IOException {
        byte[] b=frame.data;
        check(b.length>=4 && frame.us>=0 && frame.us<=60000000 &&
              frame.us%1000==0 && frame.us/1000>=ms,"invalid touch time");
        ByteBuffer buf=ByteBuffer.wrap(b);
        int a=buf.get(),k=buf.get(),n=buf.get();
        check(buf.get()==0 && n>=1 && n<=10 && k>=0 && k<n && buf.remaining()==n*9,"bad snapshot");
        int[] nextIds=new int[n],nx=new int[n],ny=new int[n];
        List<Integer> next=new ArrayList<>();
        for(int i=0;i<n;i++){
            int id=buf.get();
            nx[i]=buf.getInt();ny[i]=buf.getInt();nextIds[i]=id;
            check(id>=0 && id<32 && !next.contains(id) &&
                nx[i]>=0 && nx[i]<65536 && ny[i]>=0 && ny[i]<65536,"invalid pointer");
            next.add(id);
        }
        switch(a){
            case 0: check(active.isEmpty() && n==1 && frame.us==0,"bad DOWN");break;
            case 5:
                List<Integer> previous=new ArrayList<>(next);previous.remove(k);
                check(n>1 && previous.equals(active),"bad POINTER_DOWN");break;
            case 2: check(next.equals(active) && k==0,"bad MOVE");break;
            case 1: case 6:
                check(next.equals(active) && (a==1)==(n==1),"bad release");next.remove(k);break;
            default: throw new IOException("invalid action");
        }
        active.clear();active.addAll(next);
        ids=nextIds;x=nx;y=ny;index=k;action=a;ms=frame.us/1000;
    }
}
