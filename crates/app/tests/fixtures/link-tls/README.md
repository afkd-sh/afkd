# The link's TLS test material

`cert.der` and `key.der` are the certificate and PKCS#8 key of the loopback `wss://` server
the link's transport test opens: a self-signed ECDSA P-256 certificate for `127.0.0.1` and
`localhost`, valid for 100 years. It is not a CA (`CA:FALSE`), since webpki refuses a CA
certificate as an end entity. They are test material only and trusted by nothing else.
They were made with:

```text
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 36500 \
  -subj "/CN=localhost" -addext "basicConstraints=critical,CA:FALSE" \
  -addext "subjectAltName=IP:127.0.0.1,DNS:localhost" \
  -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=serverAuth" \
  -keyout key.pem -out cert.pem
openssl x509 -in cert.pem -outform DER -out cert.der
openssl pkcs8 -topk8 -nocrypt -in key.pem -outform DER -out key.der
```
