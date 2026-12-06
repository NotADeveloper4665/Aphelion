// CI bridge: calls the unmodified Occultation SyzygyPairing class at a pinned revision.
import com.limelight.nvstream.http.SyzygyPairing;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;

public final class OccultationPhraseProof {
    public static void main(String[] args) throws Exception {
        var input = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        String phrase = SyzygyPairing.normalizeKey(input.readLine());
        String uniqueId = input.readLine();
        byte[] nonce = SyzygyPairing.decodeHex(input.readLine(), 32);
        byte[] clientPem = SyzygyPairing.decodeHex(input.readLine(), 16384);
        byte[] serverPem = SyzygyPairing.decodeHex(input.readLine(), 16384);
        byte[] message = SyzygyPairing.message(nonce, uniqueId, clientPem);
        System.out.println(SyzygyPairing.hex(message));
        System.out.println(SyzygyPairing.hex(SyzygyPairing.proof(phrase, message)));
        System.out.println(SyzygyPairing.hex(SyzygyPairing.confirmation(phrase, message, serverPem)));
    }
}
