-- Set by the End button in the console ("panic"): sign-in is refused with the
-- same answer as a wrong password, until an administrator unlocks the account.
ALTER TABLE users ADD COLUMN locked BOOLEAN NOT NULL DEFAULT 0;
