@rust @rust-2 @copy-protocol
Feature: COPY Protocol
  Testing COPY protocol support to ensure pg_doorman handles COPY operations identically to PostgreSQL
  Including error cases like bad SQL syntax

  Background:
    Given PostgreSQL started with pg_hba.conf:
      """
      local all all trust
      host all all 127.0.0.1/32 trust
      """
    And fixtures from "tests/fixture.sql" applied
    And pg_doorman started with config:
      """
      [general]
      host = "127.0.0.1"
      port = ${DOORMAN_PORT}
      admin_username = "admin"
      admin_password = "admin"
      pg_hba.content = "host all all 127.0.0.1/32 trust"

      [pools.example_db]
      server_host = "127.0.0.1"
      server_port = ${PG_PORT}

      [[pools.example_db.users]]
      username = "example_user_1"
      password = ""
      pool_size = 10
      """

  @copy-protocol-first
  Scenario: COPY TO STDOUT with generate_series gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT * FROM generate_series(1, 10)) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-second
  Scenario: COPY TO STDOUT with CSV format gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT i, i*2, 'row_' || i FROM generate_series(1, 5) AS i) TO STDOUT WITH (FORMAT CSV)" to both
    Then we should receive identical messages from both

  @copy-protocol-third
  Scenario: COPY TO STDOUT with CSV header gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT i AS id, i*2 AS doubled, 'row_' || i AS name FROM generate_series(1, 5) AS i) TO STDOUT WITH (FORMAT CSV, HEADER)" to both
    Then we should receive identical messages from both

  @copy-protocol-fourth
  Scenario: COPY TO STDOUT with binary format gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT * FROM generate_series(1, 5)) TO STDOUT WITH (FORMAT BINARY)" to both
    Then we should receive identical messages from both

  @copy-protocol-fifth
  Scenario: COPY TO STDOUT with delimiter gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT i, i*2 FROM generate_series(1, 5) AS i) TO STDOUT WITH (DELIMITER '|')" to both
    Then we should receive identical messages from both

  @copy-protocol-sixth
  Scenario: COPY TO STDOUT empty result gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT * FROM generate_series(1, 0)) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-seventh
  Scenario: COPY TO STDOUT large dataset gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT * FROM generate_series(1, 1000)) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-error-first
  Scenario: COPY with bad SQL syntax gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELEC * FROM generate_series(1, 10)) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-error-second
  Scenario: COPY from non-existent table gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY non_existent_table_xyz TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-error-third
  Scenario: COPY with invalid format gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT 1) TO STDOUT WITH (FORMAT INVALID_FORMAT)" to both
    Then we should receive identical messages from both

  @copy-protocol-error-fourth
  Scenario: COPY with syntax error in subquery gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT * FROM) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-error-fifth
  Scenario: COPY TO with missing destination gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT 1) TO" to both
    Then we should receive identical messages from both

  @copy-protocol-error-sixth
  Scenario: COPY with unclosed parenthesis gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT * FROM generate_series(1, 10) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-from-first
  Scenario: COPY FROM STDIN basic operation gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "CREATE TEMP TABLE copy_test_pg (id int, name text)" to both
    And we send CopyFromStdin "COPY copy_test_pg FROM STDIN" with data "1\ttest1\n2\ttest2\n3\ttest3\n" to both
    And we send SimpleQuery "SELECT * FROM copy_test_pg ORDER BY id" to both
    Then we should receive identical messages from both

  @copy-protocol-from-second
  Scenario: COPY FROM STDIN with CSV format gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "CREATE TEMP TABLE copy_test_csv (id int, name text)" to both
    And we send CopyFromStdin "COPY copy_test_csv FROM STDIN WITH (FORMAT CSV)" with data "1,test1\n2,test2\n" to both
    And we send SimpleQuery "SELECT * FROM copy_test_csv ORDER BY id" to both
    Then we should receive identical messages from both

  @copy-protocol-from-third
  Scenario: COPY FROM STDIN with empty data gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "CREATE TEMP TABLE copy_test_empty (id int, name text)" to both
    And we send CopyFromStdin "COPY copy_test_empty FROM STDIN" with data "" to both
    And we send SimpleQuery "SELECT COUNT(*) FROM copy_test_empty" to both
    Then we should receive identical messages from both

  @copy-protocol-from-error-first
  Scenario: COPY FROM STDIN to non-existent table gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send CopyFromStdin "COPY non_existent_table FROM STDIN" with data "1\ttest\n" to both
    Then we should receive identical messages from both

  @copy-protocol-from-error-second
  Scenario: COPY FROM STDIN with bad SQL gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send CopyFromStdin "COPY FROM STDIN" with data "1\ttest\n" to both
    Then we should receive identical messages from both

  @copy-protocol-from-error-third
  Scenario: COPY FROM STDIN with wrong column count gives identical error
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "CREATE TEMP TABLE copy_test_cols (id int, name text, value int)" to both
    And we send CopyFromStdin "COPY copy_test_cols FROM STDIN" with data "1\ttest\n" to both
    Then we should receive identical messages from both

  @copy-protocol-mixed-first
  Scenario: Multiple COPY operations in sequence gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "COPY (SELECT 1) TO STDOUT" to both
    And we send SimpleQuery "COPY (SELECT 2) TO STDOUT" to both
    And we send SimpleQuery "COPY (SELECT 3) TO STDOUT" to both
    Then we should receive identical messages from both

  @copy-protocol-mixed-second
  Scenario: COPY interleaved with regular queries gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "SELECT 'before_copy'" to both
    And we send SimpleQuery "COPY (SELECT * FROM generate_series(1, 3)) TO STDOUT" to both
    And we send SimpleQuery "SELECT 'after_copy'" to both
    Then we should receive identical messages from both

  @copy-protocol-mixed-third
  Scenario: COPY in transaction gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "BEGIN" to both
    And we send SimpleQuery "CREATE TEMP TABLE copy_tx_test (id int)" to both
    And we send CopyFromStdin "COPY copy_tx_test FROM STDIN" with data "1\n2\n3\n" to both
    And we send SimpleQuery "COPY (SELECT * FROM copy_tx_test ORDER BY id) TO STDOUT" to both
    And we send SimpleQuery "COMMIT" to both
    Then we should receive identical messages from both

  @copy-protocol-mixed-fourth
  Scenario: COPY in rolled back transaction gives identical results
    When we login to postgres and pg_doorman as "example_user_1" with password "" and database "example_db"
    And we send SimpleQuery "BEGIN" to both
    And we send SimpleQuery "CREATE TEMP TABLE copy_rollback_test (id int)" to both
    And we send CopyFromStdin "COPY copy_rollback_test FROM STDIN" with data "1\n2\n3\n" to both
    And we send SimpleQuery "ROLLBACK" to both
    And we send SimpleQuery "SELECT EXISTS (SELECT 1 FROM pg_tables WHERE tablename = 'copy_rollback_test')" to both
    Then we should receive identical messages from both
  @copy-protocol-extended-stdin
  Scenario: COPY FROM STDIN over extended query protocol completes (#287)
    When I run shell command:
      """
      python3 - "${DOORMAN_PORT}" <<'PY'
      import socket, struct, sys

      def frame(tag: bytes, payload: bytes) -> bytes:
          return tag + struct.pack("!i", 4 + len(payload)) + payload

      def recv_msg(sock, buf):
          while True:
              if len(buf) >= 5:
                  ln = struct.unpack_from("!i", buf, 1)[0]
                  if len(buf) >= 1 + ln:
                      t = chr(buf[0])
                      body = bytes(buf[5 : 1 + ln])
                      del buf[: 1 + ln]
                      return t, body
              c = sock.recv(4096)
              assert c, "unexpected EOF"
              buf.extend(c)

      port = int(sys.argv[1])
      params = b"user\x00example_user_1\x00database\x00example_db\x00\x00"
      with socket.create_connection(("127.0.0.1", port), timeout=5.0) as s:
          s.sendall(struct.pack("!ii", 8 + len(params), 196608) + params)
          buf = bytearray()
          while True:
              t, _ = recv_msg(s, buf)
              if t == "Z":
                  break
          for sql in (b"BEGIN\x00", b"CREATE TEMP TABLE ext_copy_bdd(v int)\x00"):
              s.sendall(frame(b"Q", sql))
              while recv_msg(s, buf)[0] != "Z":
                  pass
          parse_p = b"\x00COPY ext_copy_bdd(v) FROM STDIN\x00\x00\x00"
          bind_p = b"\x00\x00\x00\x00\x00\x00\x00\x00"
          exec_p = b"\x00\x00\x00\x00\x00"
          s.sendall(frame(b"P", parse_p) + frame(b"B", bind_p) + frame(b"E", exec_p) + frame(b"S", b""))
          while True:
              t, _ = recv_msg(s, buf)
              assert t != "E", "unexpected error entering extended COPY IN"
              if t == "G":
                  break
          s.sendall(frame(b"d", b"10\n20\n30\n") + frame(b"c", b"") + frame(b"S", b""))
          saw_cc = False
          while True:
              t, body = recv_msg(s, buf)
              if t == "C" and b"COPY 3" in body:
                  saw_cc = True
              if t == "Z":
                  break
          assert saw_cc, "missing COPY 3 CommandComplete"
          s.sendall(frame(b"Q", b"SELECT SUM(v) FROM ext_copy_bdd; COMMIT;\x00"))
          rows = []
          while True:
              t, body = recv_msg(s, buf)
              if t == "D":
                  rows.append(body)
              if t == "Z":
                  break
          assert any(b"60" in r for r in rows), f"unexpected rows: {rows!r}"
      print("EXTENDED_COPY_BDD_OK")
      PY
      """
    Then the command should succeed
    And the command output should contain "EXTENDED_COPY_BDD_OK"
