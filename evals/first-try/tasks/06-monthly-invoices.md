# Summarise the month's invoices

On the last day of every month, at 23:00, run `python3 summarise.py` in
/home/lee/invoices. It reads that month's PDFs and writes a summary. If a month was
missed because the machine was off, I don't want it run later; just skip it.
