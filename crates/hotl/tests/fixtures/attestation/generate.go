package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/asn1"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"fmt"
	"math/big"
	"net/url"
	"os"
	"path/filepath"
	"time"
)

var b64 = base64.StdEncoding.EncodeToString

type authority struct {
	key  *ecdsa.PrivateKey
	cert *x509.Certificate
	der  []byte
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func newKey() *ecdsa.PrivateKey {
	k, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	must(err)
	return k
}

func newAuthority(name string) authority {
	key := newKey()
	tmpl := &x509.Certificate{
		SerialNumber:          big.NewInt(1),
		Subject:               pkix.Name{Organization: []string{"hotl test"}, CommonName: name},
		NotBefore:             time.Date(2020, 1, 1, 0, 0, 0, 0, time.UTC),
		NotAfter:              time.Date(2045, 1, 1, 0, 0, 0, 0, time.UTC),
		KeyUsage:              x509.KeyUsageCertSign | x509.KeyUsageCRLSign,
		BasicConstraintsValid: true,
		IsCA:                  true,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &key.PublicKey, key)
	must(err)
	cert, err := x509.ParseCertificate(der)
	must(err)
	return authority{key, cert, der}
}

func spki(pub *ecdsa.PublicKey) []byte {
	der, err := x509.MarshalPKIXPublicKey(pub)
	must(err)
	return der
}

func sign(key *ecdsa.PrivateKey, msg []byte) []byte {
	h := sha256.Sum256(msg)
	sig, err := ecdsa.SignASN1(rand.Reader, key, h[:])
	must(err)
	return sig
}

func oid(last int) asn1.ObjectIdentifier {
	return asn1.ObjectIdentifier{1, 3, 6, 1, 4, 1, 57264, 1, last}
}

func utf8(s string) []byte {
	der, err := asn1.MarshalWithParams(s, "utf8")
	must(err)
	return der
}

func leaf(ca authority, ctKey *ecdsa.PrivateKey, key *ecdsa.PrivateKey, signer, repo string, at time.Time) []byte {
	san, err := url.Parse(signer)
	must(err)
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(at.UnixNano()),
		NotBefore:    at,
		NotAfter:     at.Add(10 * time.Minute),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageCodeSigning},
		URIs:         []*url.URL{san},
		ExtraExtensions: []pkix.Extension{
			{Id: oid(1), Value: []byte("https://token.actions.githubusercontent.com")},
			{Id: oid(8), Value: utf8("https://token.actions.githubusercontent.com")},
			{Id: oid(9), Value: utf8(signer)},
			{Id: oid(12), Value: utf8("https://github.com/" + repo)},
		},
	}
	pre, err := x509.CreateCertificate(rand.Reader, tmpl, ca.cert, &key.PublicKey, ca.key)
	must(err)
	preCert, err := x509.ParseCertificate(pre)
	must(err)
	tbs := preCert.RawTBSCertificate
	issuerHash := sha256.Sum256(spki(&ca.key.PublicKey))
	logID := sha256.Sum256(spki(&ctKey.PublicKey))
	ts := uint64(at.Add(time.Second).UnixMilli())
	var signed bytes.Buffer
	signed.Write([]byte{0, 0})
	binary.Write(&signed, binary.BigEndian, ts)
	signed.Write([]byte{0, 1})
	signed.Write(issuerHash[:])
	signed.Write([]byte{byte(len(tbs) >> 16), byte(len(tbs) >> 8), byte(len(tbs))})
	signed.Write(tbs)
	signed.Write([]byte{0, 0})
	sctSig := sign(ctKey, signed.Bytes())
	var sct bytes.Buffer
	sct.WriteByte(0)
	sct.Write(logID[:])
	binary.Write(&sct, binary.BigEndian, ts)
	sct.Write([]byte{0, 0})
	sct.Write([]byte{4, 3})
	binary.Write(&sct, binary.BigEndian, uint16(len(sctSig)))
	sct.Write(sctSig)
	var list bytes.Buffer
	binary.Write(&list, binary.BigEndian, uint16(sct.Len()+2))
	binary.Write(&list, binary.BigEndian, uint16(sct.Len()))
	list.Write(sct.Bytes())
	value, err := asn1.Marshal(list.Bytes())
	must(err)
	tmpl.ExtraExtensions = append(tmpl.ExtraExtensions, pkix.Extension{
		Id:    asn1.ObjectIdentifier{1, 3, 6, 1, 4, 1, 11129, 2, 4, 2},
		Value: value,
	})
	der, err := x509.CreateCertificate(rand.Reader, tmpl, ca.cert, &key.PublicKey, ca.key)
	must(err)
	return der
}

type subject struct {
	Name   string            `json:"name"`
	Digest map[string]string `json:"digest"`
}

func bundle(ca authority, ctKey *ecdsa.PrivateKey, digest, signer, repo string, at time.Time) map[string]any {
	key := newKey()
	certDER := leaf(ca, ctKey, key, signer, repo, at)
	statement, err := json.Marshal(map[string]any{
		"_type":         "https://in-toto.io/Statement/v1",
		"subject":       []subject{{Name: "hotl-x86_64-unknown-linux-gnu.tar.gz", Digest: map[string]string{"sha256": digest}}},
		"predicateType": "https://slsa.dev/provenance/v1",
		"predicate":     map[string]any{},
	})
	must(err)
	payloadType := "application/vnd.in-toto+json"
	pae := fmt.Sprintf("DSSEv1 %d %s %d %s", len(payloadType), payloadType, len(statement), statement)
	sig := sign(key, []byte(pae))
	envelope := fmt.Sprintf(`{"payload":"%s","payloadType":"%s","signatures":[{"sig":"%s"}]}`, b64(statement), payloadType, b64(sig))
	envelopeHash := sha256.Sum256([]byte(envelope))
	payloadHash := sha256.Sum256(statement)
	certPEM := pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: certDER})
	body, err := json.Marshal(map[string]any{
		"apiVersion": "0.0.1",
		"kind":       "dsse",
		"spec": map[string]any{
			"envelopeHash": map[string]string{"algorithm": "sha256", "value": hex.EncodeToString(envelopeHash[:])},
			"payloadHash":  map[string]string{"algorithm": "sha256", "value": hex.EncodeToString(payloadHash[:])},
			"signatures":   []map[string]string{{"signature": b64(sig), "verifier": b64(certPEM)}},
		},
	})
	must(err)
	logID := sha256.Sum256(spki(&ctKey.PublicKey))
	root := sha256.Sum256(body)
	return map[string]any{
		"mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
		"verificationMaterial": map[string]any{
			"certificate": map[string]string{"rawBytes": b64(certDER)},
			"tlogEntries": []map[string]any{{
				"logIndex":          "1",
				"logId":             map[string]string{"keyId": b64(logID[:])},
				"kindVersion":       map[string]string{"kind": "dsse", "version": "0.0.1"},
				"integratedTime":    fmt.Sprint(at.Add(2 * time.Second).Unix()),
				"inclusionPromise":  map[string]string{"signedEntryTimestamp": b64([]byte("unused"))},
				"inclusionProof": map[string]any{
					"logIndex":   "1",
					"rootHash":   b64(root[:]),
					"treeSize":   "2",
					"hashes":     []string{b64(root[:])},
					"checkpoint": map[string]string{"envelope": "hotl test log\n2\n" + b64(root[:]) + "\n"},
				},
				"canonicalizedBody": b64(body),
			}},
			"timestampVerificationData": map[string]any{},
		},
		"dsseEnvelope": map[string]any{
			"payload":     b64(statement),
			"payloadType": payloadType,
			"signatures":  []map[string]string{{"sig": b64(sig)}},
		},
	}
}

func archive() []byte {
	var raw bytes.Buffer
	tw := tar.NewWriter(&raw)
	script := []byte("#!/bin/sh\necho \"hotl 0.8.0\"\n")
	must(tw.WriteHeader(&tar.Header{Name: "hotl", Mode: 0o755, Size: int64(len(script)), ModTime: time.Unix(0, 0), Format: tar.FormatGNU}))
	_, err := tw.Write(script)
	must(err)
	must(tw.Close())
	var gz bytes.Buffer
	zw := gzip.NewWriter(&gz)
	_, err = zw.Write(raw.Bytes())
	must(err)
	must(zw.Close())
	return gz.Bytes()
}

func write(dir, name string, v any) {
	var out []byte
	switch b := v.(type) {
	case []byte:
		out = b
	default:
		j, err := json.MarshalIndent(v, "", "  ")
		must(err)
		out = append(j, '\n')
	}
	must(os.WriteFile(filepath.Join(dir, name), out, 0o644))
}

func trustedRoot(ca authority, ctKey *ecdsa.PrivateKey) map[string]any {
	logID := sha256.Sum256(spki(&ctKey.PublicKey))
	return map[string]any{
		"mediaType": "application/vnd.dev.sigstore.trustedroot+json;version=0.1",
		"tlogs":     []any{},
		"certificateAuthorities": []map[string]any{{
			"subject":   map[string]string{"organization": "hotl test", "commonName": "hotl test signing authority"},
			"uri":       "https://fulcio.invalid",
			"certChain": map[string]any{"certificates": []map[string]string{{"rawBytes": b64(ca.der)}}},
			"validFor":  map[string]string{"start": "2020-01-01T00:00:00Z"},
		}},
		"ctlogs": []map[string]any{{
			"baseUrl":       "https://ctfe.invalid",
			"hashAlgorithm": "SHA2_256",
			"publicKey": map[string]any{
				"rawBytes":   b64(spki(&ctKey.PublicKey)),
				"keyDetails": "PKIX_ECDSA_P256_SHA_256",
				"validFor":   map[string]string{"start": "2020-01-01T00:00:00Z"},
			},
			"logId": map[string]string{"keyId": b64(logID[:])},
		}},
		"timestampAuthorities": []any{},
	}
}

func main() {
	dir := os.Args[1]
	ca := newAuthority("hotl test signing authority")
	stranger := newAuthority("someone else's signing authority")
	ctKey := newKey()
	gz := archive()
	sum := sha256.Sum256(gz)
	digest := hex.EncodeToString(sum[:])
	at := time.Date(2026, 12, 1, 12, 0, 0, 0, time.UTC)
	release := "https://github.com/nrakochy/hotl/.github/workflows/release.yml@refs/tags/v0.8.0"
	list := func(b map[string]any) map[string]any {
		return map[string]any{"attestations": []map[string]any{{"repository_id": 1, "bundle": b}}}
	}
	write(dir, "hotl.tar.gz", gz)
	write(dir, "trusted_root.json", trustedRoot(ca, ctKey))
	write(dir, "valid.json", list(bundle(ca, ctKey, digest, release, "nrakochy/hotl", at)))
	write(dir, "other-repository.json", list(bundle(ca, ctKey, digest, "https://github.com/someone/hotl/.github/workflows/release.yml@refs/tags/v0.8.0", "someone/hotl", at)))
	write(dir, "other-workflow.json", list(bundle(ca, ctKey, digest, "https://github.com/nrakochy/hotl/.github/workflows/ci.yml@refs/tags/v0.8.0", "nrakochy/hotl", at)))
	write(dir, "untrusted-signer.json", list(bundle(stranger, ctKey, digest, release, "nrakochy/hotl", at)))
}
