package org.ioslinuxqualification.androidpeer;

import android.app.Activity;
import android.os.Bundle;
import android.os.SystemClock;
import android.widget.TextView;
import org.json.JSONArray;
import org.json.JSONObject;

import java.io.DataInputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

public final class PeerActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedState) {
        super.onCreate(savedState);
        TextView status = new TextView(this);
        status.setText("Waiting for qualification iOS peer");
        status.setTextSize(22);
        status.setPadding(36, 120, 36, 36);
        setContentView(status);
        String token = getIntent().getStringExtra("room");
        int port = getIntent().getIntExtra("port", -1);
        new Thread(() -> exercise(token, port, status), "ios-peer-fixture").start();
    }

    private void exercise(String token, int port, TextView status) {
        String outcome = "failed";
        String error = null;
        JSONArray samples = new JSONArray();
        try {
            if (token == null || !token.matches("[a-f0-9]{32}") || port < 1 || port > 65535) {
                throw new IOException("Invalid local qualification endpoint");
            }
            for (int round = 1; round <= 4; round++) {
                long started = SystemClock.elapsedRealtimeNanos();
                byte[] request = frame("JOIN", token, round);
                byte[] expected = frame("ACK", token, round);
                byte[] reply = new byte[expected.length];
                try (Socket connection = new Socket()) {
                    connection.connect(new InetSocketAddress("127.0.0.1", port), 8000);
                    connection.setSoTimeout(8000);
                    connection.getOutputStream().write(request);
                    new DataInputStream(connection.getInputStream()).readFully(reply);
                }
                if (!Arrays.equals(reply, expected)) throw new IOException("Incorrect acknowledgement for round " + round);
                samples.put(new JSONObject().put("round", round).put("bytes", reply.length)
                    .put("connect_and_exchange_ms", (SystemClock.elapsedRealtimeNanos() - started) / 1_000_000.0));
            }
            outcome = "passed";
        } catch (Exception failure) {
            error = failure.getClass().getSimpleName() + ": " + failure.getMessage();
        }
        try (OutputStream file = openFileOutput("peer-observations.json", MODE_PRIVATE)) {
            JSONObject result = new JSONObject().put("outcome", outcome).put("samples", samples);
            if (error != null) result.put("error", error);
            file.write(result.toString().getBytes(StandardCharsets.UTF_8));
        } catch (Exception failure) {
            android.util.Log.e("QualificationPeer", "Could not persist the result", failure);
        }
        String label = "iOS peer exchange " + outcome + " (" + samples.length() + " rounds)";
        runOnUiThread(() -> status.setText(label));
    }

    private static byte[] frame(String operation, String token, int round) {
        return (operation + " " + token + " " + round + "\n").getBytes(StandardCharsets.UTF_8);
    }
}
