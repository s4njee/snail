#!/usr/bin/env python3
"""Loopback-only fixture. Supports SMTP AUTH PLAIN after STARTTLS and does not send mail."""
import base64
import socketserver
import ssl
import sys
from pathlib import Path

certificate, private_key, port_path = sys.argv[1:]
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(certificate, private_key)


class Smtp(socketserver.BaseRequestHandler):
    def handle(self):
        connection = self.request
        file = connection.makefile("rb")
        encrypted = False
        connection.sendall(b"220 test.example ESMTP\r\n")
        try:
            while line := file.readline(2048):
                parts = line.strip().split()
                if not parts:
                    break
                verb = parts[0].upper()
                if verb == b"EHLO":
                    response = (
                        b"250-test.example\r\n250 AUTH PLAIN\r\n"
                        if encrypted else b"250-test.example\r\n250 STARTTLS\r\n"
                    )
                elif verb == b"STARTTLS" and not encrypted:
                    connection.sendall(b"220 Ready to start TLS\r\n")
                    file.close()
                    connection = context.wrap_socket(connection, server_side=True)
                    file = connection.makefile("rb")
                    encrypted = True
                    continue
                elif verb == b"AUTH" and encrypted and len(parts) == 3 and parts[1].upper() == b"PLAIN":
                    decoded = base64.b64decode(parts[2], validate=True).split(b"\x00")
                    response = (
                        b"235 2.7.0 Signed in\r\n" if len(decoded) == 3 and decoded[-1] == b"test"
                        else b"535 5.7.8 Invalid credentials\r\n"
                    )
                elif verb == b"QUIT":
                    connection.sendall(b"221 Bye\r\n")
                    break
                else:
                    response = b"502 Command not implemented\r\n"
                connection.sendall(response)
        finally:
            file.close()
            connection.close()


with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Smtp) as server:
    Path(port_path).write_text(str(server.server_address[1]))
    server.serve_forever()
