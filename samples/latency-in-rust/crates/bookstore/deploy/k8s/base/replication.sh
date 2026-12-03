# Run once by the postgres image when it creates the database: lets read
# replicas in another region (step 3) stream the write-ahead log.
echo "host replication all all scram-sha-256" >> "$PGDATA/pg_hba.conf"
