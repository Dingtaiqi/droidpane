// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import java.io.IOException;
import java.nio.ByteBuffer;
import static link.Wire.*;

/** A lab is a separate, fail-closed route. It never enables the usage mix. */
final class AudioMode {
    final boolean adaptive,lab;
    private AudioMode(boolean adaptive,boolean lab){this.adaptive=adaptive;this.lab=lab;}

    static AudioMode parse(Frame frame,boolean namedLab) throws IOException {
        check(frame.display==0 && frame.seq==0 && frame.us==0,"invalid audio endpoint");
        if(frame.type==LAB_AUDIO){
            check(namedLab && frame.data.length==4,"unbound lab audio");
            int mode=ByteBuffer.wrap(frame.data).getInt();
            check(mode==0 || mode==1,"invalid lab mode");
            return new AudioMode(mode==1,true);
        }
        check(!namedLab && frame.data.length==0 && (frame.type==AUDIO || frame.type==ADAPTIVE_AUDIO),
                "invalid playback mode");
        return new AudioMode(frame.type==ADAPTIVE_AUDIO,false);
    }

    static void shellRule(Class<?> rule,Object builder,int uid) throws Exception {
        check(uid==2000,"wrong audio owner");
        int match=rule.getField("RULE_MATCH_UID").getInt(null);
        builder.getClass().getMethod("addMixRule",int.class,Object.class)
                .invoke(builder,match,Integer.valueOf(uid));
    }
}
